use std::{
    collections::{HashMap, VecDeque},
    str::FromStr,
    sync::{Arc, RwLock, atomic},
    time::Duration,
};

use crossbeam_channel::{Receiver, TryRecvError};
use jsonrpc_core::{Error, ErrorCode, Result};
use jsonrpc_derive::rpc;
use jsonrpc_pubsub::{
    SubscriptionId,
    typed::{Sink, Subscriber},
};
use solana_account_decoder::{UiAccount, UiAccountEncoding};
use solana_client::{
    rpc_config::{
        RpcBlockConfig, RpcBlockSubscribeConfig, RpcBlockSubscribeFilter,
        RpcSignatureSubscribeConfig, RpcTransactionConfig, RpcTransactionLogsFilter,
    },
    rpc_filter::RpcFilterType,
    rpc_response::{
        ProcessedSignatureResult, ReceivedSignatureResult, RpcBlockUpdate, RpcKeyedAccount,
        RpcLogsResponse, RpcResponseContext, RpcSignatureResult,
    },
};
use solana_clock::Slot;
use solana_commitment_config::CommitmentConfig;
use solana_pubkey::Pubkey;
use solana_rpc_client_api::response::{Response as RpcResponse, SlotInfo, SlotUpdate};
use solana_signature::Signature;
use solana_transaction_status::UiTransactionEncoding;
use tokio::sync::Notify;

use super::{State, SurfnetRpcContext, SurfpoolWebsocketMeta};
use crate::{
    rpc::utils::{MAX_SUPPORTED_TRANSACTION_VERSION, optimize_filters, verify_filters},
    surfnet::{
        GetTransactionResult, LocalSignatureStatusOrSubscription, SignatureSubscriptionType,
    },
};

/// How long a subscription task waits for a notification before it re-checks whether its
/// subscription is still active.
const SUBSCRIPTION_RECHECK: Duration = Duration::from_millis(50);

/// Most updates one subscription keeps while it waits for its commitment slot.
const MAX_PENDING_UPDATES: usize = 1024;

/// `try_recv`, after waiting up to `timeout` for the SVM to signal `wake` if the channel is empty
/// (or for `timeout` if it is disconnected, as the polling loops did).
async fn recv_within<T>(
    rx: &Receiver<T>,
    wake: &Notify,
    timeout: Duration,
) -> std::result::Result<T, TryRecvError> {
    let notified = wake.notified();
    tokio::pin!(notified);
    // Registered before the check, so a send between the check and the wait still wakes us.
    notified.as_mut().enable();
    match rx.try_recv() {
        Err(TryRecvError::Empty) => {
            let _ = tokio::time::timeout(timeout, notified).await;
            rx.try_recv()
        }
        Err(TryRecvError::Disconnected) => {
            tokio::time::sleep(timeout).await;
            Err(TryRecvError::Disconnected)
        }
        received => received,
    }
}

/// A notification for an update produced at `slot`.
#[allow(clippy::disallowed_methods)] // notifications carry the slot of their event, not a read
fn notification<T>(slot: Slot, value: T) -> RpcResponse<T> {
    RpcResponse {
        context: RpcResponseContext::new(slot),
        value,
    }
}

/// Configuration for account subscription requests.
///
/// This struct defines the parameters that clients can specify when subscribing
/// to account change notifications through WebSocket connections. It allows customization
/// of both the commitment level for updates and the encoding format for account data.
///
/// ## Fields
/// - `commitment`: Optional commitment configuration specifying when to send notifications
///   (processed, confirmed, or finalized). Defaults to the node's default commitment level.
/// - `encoding`: Optional encoding format for account data serialization (base58, base64, jsonParsed, etc.).
///   Defaults to base58 encoding if not specified.
///
/// ## Usage
/// Clients can provide this configuration to customize their subscription behavior:
/// - Set commitment level to control notification timing based on confirmation status
/// - Set encoding to specify the preferred format for receiving account data
///
/// ## Example Usage
/// ```json
/// {
///   "commitment": "confirmed",
///   "encoding": "base64"
/// }
/// ```
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RpcAccountSubscribeConfig {
    #[serde(flatten)]
    pub commitment: Option<CommitmentConfig>,
    pub encoding: Option<UiAccountEncoding>,
}

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct RpcProgramSubscribeConfig {
    #[serde(flatten)]
    pub commitment: Option<CommitmentConfig>,
    pub encoding: Option<UiAccountEncoding>,
    pub filters: Option<Vec<RpcFilterType>>,
}

#[rpc]
pub trait Rpc {
    type Metadata;

    /// Subscribe to signature status notifications via WebSocket.
    ///
    /// This method allows clients to subscribe to status updates for a specific transaction signature.
    /// The subscriber will receive notifications when the transaction reaches the desired confirmation level
    /// or when it's initially received by the network (if configured).
    ///
    /// ## Parameters
    /// - `meta`: WebSocket metadata containing RPC context and connection information.
    /// - `subscriber`: The subscription sink for sending signature status notifications to the client.
    /// - `signature_str`: The transaction signature to monitor, as a base-58 encoded string.
    /// - `config`: Optional configuration specifying commitment level and notification preferences.
    ///
    /// ## Returns
    /// This method does not return a value directly. Instead, it establishes a WebSocket subscription
    /// that will send `RpcResponse<RpcSignatureResult>` notifications to the subscriber when the
    /// transaction status changes.
    ///
    /// ## Example WebSocket Request
    /// ```json
    /// {
    ///   "jsonrpc": "2.0",
    ///   "id": 1,
    ///   "method": "signatureSubscribe",
    ///   "params": [
    ///     "2id3YC2jK9G5Wo2phDx4gJVAew8DcY5NAojnVuao8rkxwPYPe8cSwE5GzhEgJA2y8fVjDEo6iR6ykBvDxrTQrtpb",
    ///     {
    ///       "commitment": "finalized",
    ///       "enableReceivedNotification": false
    ///     }
    ///   ]
    /// }
    /// ```
    ///
    /// ## Example WebSocket Response (Subscription Confirmation)
    /// ```json
    /// {
    ///   "jsonrpc": "2.0",
    ///   "result": 0,
    ///   "id": 1
    /// }
    /// ```
    ///
    /// ## Example WebSocket Notification
    /// ```json
    /// {
    ///   "jsonrpc": "2.0",
    ///   "method": "signatureNotification",
    ///   "params": {
    ///     "result": {
    ///       "context": {
    ///         "slot": 5207624
    ///       },
    ///       "value": {
    ///         "err": null
    ///       }
    ///     },
    ///     "subscription": 0
    ///   }
    /// }
    /// ```
    ///
    /// ## Notes
    /// - If the transaction already exists with the desired confirmation status, the subscriber
    ///   will be notified immediately and the subscription will complete.
    /// - The subscription automatically terminates after sending the first matching notification.
    /// - Invalid signature formats will cause the subscription to be rejected with an error.
    /// - Each subscription runs in its own async task for optimal performance.
    ///
    /// ## See Also
    /// - `signatureUnsubscribe`: Remove an active signature subscription
    /// - `getSignatureStatuses`: Get current status of multiple signatures
    #[pubsub(
        subscription = "signatureNotification",
        subscribe,
        name = "signatureSubscribe"
    )]
    fn signature_subscribe(
        &self,
        meta: Self::Metadata,
        subscriber: Subscriber<RpcResponse<RpcSignatureResult>>,
        signature_str: String,
        config: Option<RpcSignatureSubscribeConfig>,
    );

    /// Unsubscribe from signature status notifications.
    ///
    /// This method removes an active signature subscription, stopping further notifications
    /// for the specified subscription ID.
    ///
    /// ## Parameters
    /// - `meta`: Optional WebSocket metadata containing connection information.
    /// - `subscription`: The subscription ID to remove, as returned by `signatureSubscribe`.
    ///
    /// ## Returns
    /// A `Result<bool>` indicating whether the unsubscription was successful:
    /// - `Ok(true)` if the subscription was successfully removed
    /// - `Err(Error)` with `InvalidParams` if the subscription ID doesn't exist
    ///
    /// ## Example WebSocket Request
    /// ```json
    /// {
    ///   "jsonrpc": "2.0",
    ///   "id": 1,
    ///   "method": "signatureUnsubscribe",
    ///   "params": [0]
    /// }
    /// ```
    ///
    /// ## Example WebSocket Response
    /// ```json
    /// {
    ///   "jsonrpc": "2.0",
    ///   "result": true,
    ///   "id": 1
    /// }
    /// ```
    ///
    /// ## Notes
    /// - Attempting to unsubscribe from a non-existent subscription will return an error.
    /// - Successfully unsubscribed connections will no longer receive notifications.
    /// - This method is thread-safe and can be called concurrently.
    ///
    /// ## See Also
    /// - `signatureSubscribe`: Create a signature status subscription
    #[pubsub(
        subscription = "signatureNotification",
        unsubscribe,
        name = "signatureUnsubscribe"
    )]
    fn signature_unsubscribe(
        &self,
        meta: Option<Self::Metadata>,
        subscription: SubscriptionId,
    ) -> Result<bool>;

    /// Subscribe to account change notifications via WebSocket.
    ///
    /// This method allows clients to subscribe to updates for a specific account.
    /// The subscriber will receive notifications whenever the account's data, lamports balance,
    /// ownership, or other properties change.
    ///
    /// ## Parameters
    /// - `meta`: WebSocket metadata containing RPC context and connection information.
    /// - `subscriber`: The subscription sink for sending account update notifications to the client.
    /// - `pubkey_str`: The account public key to monitor, as a base-58 encoded string.
    /// - `config`: Optional configuration specifying commitment level and encoding format for account data.
    ///
    /// ## Returns
    /// This method does not return a value directly. Instead, it establishes a continuous WebSocket
    /// subscription that will send `RpcResponse<UiAccount>` notifications to the subscriber whenever
    /// the account state changes.
    ///
    /// ## Example WebSocket Request
    /// ```json
    /// {
    ///   "jsonrpc": "2.0",
    ///   "id": 1,
    ///   "method": "accountSubscribe",
    ///   "params": [
    ///     "CM78CPUeXjn8o3yroDHxUtKsZZgoy4GPkPPXfouKNH12",
    ///     {
    ///       "commitment": "finalized",
    ///       "encoding": "base64"
    ///     }
    ///   ]
    /// }
    /// ```
    ///
    /// ## Example WebSocket Response (Subscription Confirmation)
    /// ```json
    /// {
    ///   "jsonrpc": "2.0",
    ///   "result": 23784,
    ///   "id": 1
    /// }
    /// ```
    ///
    /// ## Example WebSocket Notification
    /// ```json
    /// {
    ///   "jsonrpc": "2.0",
    ///   "method": "accountNotification",
    ///   "params": {
    ///     "result": {
    ///       "context": {
    ///         "slot": 5208469
    ///       },
    ///       "value": {
    ///         "data": ["base64EncodedAccountData", "base64"],
    ///         "executable": false,
    ///         "lamports": 33594,
    ///         "owner": "11111111111111111111111111111112",
    ///         "rentEpoch": 636
    ///       }
    ///     },
    ///     "subscription": 23784
    ///   }
    /// }
    /// ```
    ///
    /// ## Notes
    /// - The subscription remains active until explicitly unsubscribed or the connection is closed.
    /// - Account notifications are sent whenever any aspect of the account changes.
    /// - The encoding format specified in the config determines how account data is serialized.
    /// - Invalid public key formats will cause the subscription to be rejected with an error.
    /// - Each subscription runs in its own async task to ensure optimal performance.
    ///
    /// ## See Also
    /// - `accountUnsubscribe`: Remove an active account subscription
    /// - `getAccountInfo`: Get current account information
    #[pubsub(
        subscription = "accountNotification",
        subscribe,
        name = "accountSubscribe"
    )]
    fn account_subscribe(
        &self,
        meta: Self::Metadata,
        subscriber: Subscriber<RpcResponse<UiAccount>>,
        pubkey_str: String,
        config: Option<RpcAccountSubscribeConfig>,
    );

    /// Unsubscribe from account change notifications.
    ///
    /// This method removes an active account subscription, stopping further notifications
    /// for the specified subscription ID. The monitoring task will automatically terminate
    /// when the subscription is removed.
    ///
    /// ## Parameters
    /// - `meta`: Optional WebSocket metadata containing connection information.
    /// - `subscription`: The subscription ID to remove, as returned by `accountSubscribe`.
    ///
    /// ## Returns
    /// A `Result<bool>` indicating whether the unsubscription was successful:
    /// - `Ok(true)` if the subscription was successfully removed
    /// - `Err(Error)` with `InvalidParams` if the subscription ID doesn't exist
    ///
    /// ## Example WebSocket Request
    /// ```json
    /// {
    ///   "jsonrpc": "2.0",
    ///   "id": 1,
    ///   "method": "accountUnsubscribe",
    ///   "params": [23784]
    /// }
    /// ```
    ///
    /// ## Example WebSocket Response
    /// ```json
    /// {
    ///   "jsonrpc": "2.0",
    ///   "result": true,
    ///   "id": 1
    /// }
    /// ```
    ///
    /// ## Notes
    /// - Attempting to unsubscribe from a non-existent subscription will return an error.
    /// - Successfully unsubscribed connections will no longer receive account notifications.
    /// - The monitoring task automatically detects subscription removal and terminates gracefully.
    /// - This method is thread-safe and can be called concurrently.
    ///
    /// ## See Also
    /// - `accountSubscribe`: Create an account change subscription
    #[pubsub(
        subscription = "accountNotification",
        unsubscribe,
        name = "accountUnsubscribe"
    )]
    fn account_unsubscribe(
        &self,
        meta: Option<Self::Metadata>,
        subscription: SubscriptionId,
    ) -> Result<bool>;

    /// Subscribe to slot notifications.
    ///
    /// This method allows clients to subscribe to updates for a specific slot.
    /// The subscriber will receive notifications whenever the slot changes.
    ///
    /// ## Parameters
    /// - `meta`: WebSocket metadata containing RPC context and connection information.
    /// - `subscriber`: The subscription sink for sending slot update notifications to the client.
    ///
    /// ## Returns
    /// This method does not return a value directly. Instead, it establishes a continuous WebSocket
    /// subscription that will send `SlotInfo` notifications to the subscriber whenever
    /// the slot changes.
    ///
    /// ## Example WebSocket Request
    /// ```json
    /// {
    ///   "jsonrpc": "2.0",
    ///   "id": 1,
    ///   "method": "slotSubscribe",
    ///   "params": [
    ///     {
    ///       "commitment": "finalized"
    ///     }
    ///   ]
    /// }
    /// ```
    ///
    /// ## Example WebSocket Response (Subscription Confirmation)
    /// ```json
    /// {
    ///   "jsonrpc": "2.0",
    ///   "result": 5207624,
    ///   "id": 1
    /// }
    /// ```
    ///
    /// ## Example WebSocket Notification
    /// ```json
    /// {
    ///   "jsonrpc": "2.0",
    ///   "method": "slotNotification",
    ///   "params": {
    ///     "result": {
    ///       "slot": 5207624
    ///     },
    ///     "subscription": 5207624
    ///   }
    /// }
    /// ```
    ///
    /// ## Notes
    /// - The subscription remains active until explicitly unsubscribed or the connection is closed.
    /// - Slot notifications are sent whenever the slot changes.
    /// - The subscription automatically terminates when the slot changes.
    /// - Each subscription runs in its own async task for optimal performance.
    ///
    /// ## See Also
    /// - `slotUnsubscribe`: Remove an active slot subscription
    #[pubsub(subscription = "slotNotification", subscribe, name = "slotSubscribe")]
    fn slot_subscribe(&self, meta: Self::Metadata, subscriber: Subscriber<SlotInfo>);

    /// Unsubscribe from slot notifications.
    ///
    /// This method removes an active slot subscription, stopping further notifications
    /// for the specified subscription ID.
    ///
    /// ## Parameters
    /// - `meta`: Optional WebSocket metadata containing connection information.
    /// - `subscription`: The subscription ID to remove, as returned by `slotSubscribe`.
    ///
    /// ## Returns
    /// A `Result<bool>` indicating whether the unsubscription was successful:
    /// - `Ok(true)` if the subscription was successfully removed
    /// - `Err(Error)` with `InvalidParams` if the subscription ID doesn't exist
    ///
    /// ## Example WebSocket Request
    /// ```json
    /// {
    ///   "jsonrpc": "2.0",
    ///   "id": 1,
    ///   "method": "slotUnsubscribe",
    ///   "params": [0]
    /// }
    /// ```
    ///
    /// ## Example WebSocket Response
    /// ```json
    /// {
    ///   "jsonrpc": "2.0",
    ///   "result": true,
    ///   "id": 1
    /// }
    /// ```
    ///
    /// ## Notes
    /// - Attempting to unsubscribe from a non-existent subscription will return an error.
    /// - Successfully unsubscribed connections will no longer receive notifications.
    /// - This method is thread-safe and can be called concurrently.
    ///
    /// ## See Also
    /// - `slotSubscribe`: Create a slot subscription
    #[pubsub(
        subscription = "slotNotification",
        unsubscribe,
        name = "slotUnsubscribe"
    )]
    fn slot_unsubscribe(
        &self,
        meta: Option<Self::Metadata>,
        subscription: SubscriptionId,
    ) -> Result<bool>;

    /// Subscribe to logs notifications.
    ///
    /// This method allows clients to subscribe to transaction log messages
    /// emitted during transaction execution. It supports filtering by signature,
    /// account mentions, or all transactions.
    ///
    /// ## Parameters
    /// - `meta`: WebSocket metadata containing RPC context and connection information.
    /// - `subscriber`: The subscription sink for sending log notifications to the client.
    /// - `mentions`: Optional filter for the subscription: can be a specific signature, account, or `"all"`.
    /// - `commitment`: Optional commitment level for filtering logs by block finality.
    ///
    /// ## Returns
    /// This method establishes a continuous WebSocket subscription that streams
    /// `RpcLogsResponse` notifications as new transactions are processed.
    ///
    /// ## Example WebSocket Request
    /// ```json
    /// {
    ///   "jsonrpc": "2.0",
    ///   "id": 1,
    ///   "method": "logsSubscribe",
    ///   "params": [
    ///     {
    ///       "mentions": ["11111111111111111111111111111111"]
    ///     },
    ///     {
    ///       "commitment": "finalized"
    ///     }
    ///   ]
    /// }
    /// ```
    ///
    /// ## Example WebSocket Response (Subscription Confirmation)
    /// ```json
    /// {
    ///   "jsonrpc": "2.0",
    ///   "result": 42,
    ///   "id": 1
    /// }
    /// ```
    ///
    /// ## Example WebSocket Notification
    /// ```json
    /// {
    ///   "jsonrpc": "2.0",
    ///   "method": "logsNotification",
    ///   "params": {
    ///     "result": {
    ///       "signature": "3s6n...",
    ///       "err": null,
    ///       "logs": ["Program 111111... invoke [1]", "Program 111111... success"]
    ///     },
    ///     "subscription": 42
    ///   }
    /// }
    /// ```
    ///
    /// ## Notes
    /// - The subscription remains active until explicitly unsubscribed or the connection is closed.
    /// - Each log subscription runs independently and supports filtering.
    /// - Log messages may be truncated depending on cluster configuration.
    ///
    /// ## See Also
    /// - `logsUnsubscribe`: Remove an active logs subscription.
    #[pubsub(subscription = "logsNotification", subscribe, name = "logsSubscribe")]
    fn logs_subscribe(
        &self,
        meta: Self::Metadata,
        subscriber: Subscriber<RpcResponse<RpcLogsResponse>>,
        mentions: Option<RpcTransactionLogsFilter>,
        commitment: Option<CommitmentConfig>,
    );

    /// Unsubscribe from logs notifications.
    ///
    /// This method removes an active logs subscription, stopping further notifications
    /// for the specified subscription ID.
    ///
    /// ## Parameters
    /// - `meta`: Optional WebSocket metadata containing connection information.
    /// - `subscription`: The subscription ID to remove, as returned by `logsSubscribe`.
    ///
    /// ## Returns
    /// A `Result<bool>` indicating whether the unsubscription was successful:
    /// - `Ok(true)` if the subscription was successfully removed.
    /// - `Err(Error)` with `InvalidParams` if the subscription ID is not recognized.
    ///
    /// ## Example WebSocket Request
    /// ```json
    /// {
    ///   "jsonrpc": "2.0",
    ///   "id": 1,
    ///   "method": "logsUnsubscribe",
    ///   "params": [42]
    /// }
    /// ```
    ///
    /// ## Example WebSocket Response
    /// ```json
    /// {
    ///   "jsonrpc": "2.0",
    ///   "result": true,
    ///   "id": 1
    /// }
    /// ```
    ///
    /// ## Notes
    /// - Unsubscribing from a non-existent subscription ID returns an error.
    /// - Successfully unsubscribed clients will no longer receive logs notifications.
    /// - This method is thread-safe and may be called concurrently.
    ///
    /// ## See Also
    /// - `logsSubscribe`: Create a logs subscription.
    #[pubsub(
        subscription = "logsNotification",
        unsubscribe,
        name = "logsUnsubscribe"
    )]
    fn logs_unsubscribe(
        &self,
        meta: Option<Self::Metadata>,
        subscription: SubscriptionId,
    ) -> Result<bool>;

    #[pubsub(subscription = "rootNotification", subscribe, name = "rootSubscribe")]
    fn root_subscribe(&self, meta: Self::Metadata, subscriber: Subscriber<RpcResponse<()>>);

    #[pubsub(
        subscription = "rootNotification",
        unsubscribe,
        name = "rootUnsubscribe"
    )]
    fn root_unsubscribe(
        &self,
        meta: Option<Self::Metadata>,
        subscription: SubscriptionId,
    ) -> Result<bool>;

    /// Subscribe to notifications for all accounts owned by a specific program via WebSocket.
    ///
    /// This method allows clients to subscribe to updates for any account whose `owner`
    /// matches the given program ID. Notifications are sent whenever an account owned by
    /// the program is created, updated, or deleted.
    ///
    /// ## Parameters
    /// - `meta`: WebSocket metadata containing RPC context and connection information.
    /// - `subscriber`: The subscription sink for sending program account notifications to the client.
    /// - `pubkey_str`: The program public key to monitor, as a base-58 encoded string.
    /// - `config`: Optional configuration specifying commitment level, encoding format, and filters.
    ///
    /// ## Returns
    /// This method does not return a value directly. Instead, it establishes a continuous WebSocket
    /// subscription that will send `RpcResponse<RpcKeyedAccount>` notifications to the subscriber
    /// whenever an account owned by the program changes.
    ///
    /// ## Filters
    /// The optional config may include filters to narrow which account updates trigger notifications:
    /// - `dataSize`: Only notify for accounts with a specific data length (in bytes).
    /// - `memcmp`: Only notify for accounts whose data matches specific bytes at a given offset.
    ///
    /// ## Example WebSocket Request
    /// ```json
    /// {
    ///   "jsonrpc": "2.0",
    ///   "id": 1,
    ///   "method": "programSubscribe",
    ///   "params": [
    ///     "11111111111111111111111111111111",
    ///     {
    ///       "encoding": "base64",
    ///       "filters": [
    ///         { "dataSize": 80 }
    ///       ]
    ///     }
    ///   ]
    /// }
    /// ```
    ///
    /// ## Example WebSocket Response (Subscription Confirmation)
    /// ```json
    /// {
    ///   "jsonrpc": "2.0",
    ///   "result": 24040,
    ///   "id": 1
    /// }
    /// ```
    ///
    /// ## Example WebSocket Notification
    /// ```json
    /// {
    ///   "jsonrpc": "2.0",
    ///   "method": "programNotification",
    ///   "params": {
    ///     "result": {
    ///       "context": { "slot": 5208469 },
    ///       "value": {
    ///         "pubkey": "H4vnBqifaSACnKa7acsxstsY1iV1bvJNxsCY7enrd1hq",
    ///         "account": {
    ///           "data": ["base64data", "base64"],
    ///           "executable": false,
    ///           "lamports": 33594,
    ///           "owner": "11111111111111111111111111111111",
    ///           "rentEpoch": 636,
    ///           "space": 36
    ///         }
    ///       }
    ///     },
    ///     "subscription": 24040
    ///   }
    /// }
    /// ```
    ///
    /// ## Notes
    /// - The subscription remains active until explicitly unsubscribed or the connection is closed.
    /// - Notifications include both the account pubkey and the full account data.
    /// - Invalid public key formats will cause the subscription to be rejected with an error.
    /// - Each subscription runs in its own async task for optimal performance.
    ///
    /// ## See Also
    /// - `programUnsubscribe`: Remove an active program subscription
    /// - `getProgramAccounts`: Get current accounts for a program
    #[pubsub(
        subscription = "programNotification",
        subscribe,
        name = "programSubscribe"
    )]
    fn program_subscribe(
        &self,
        meta: Self::Metadata,
        subscriber: Subscriber<RpcResponse<RpcKeyedAccount>>,
        pubkey_str: String,
        config: Option<RpcProgramSubscribeConfig>,
    );

    /// Unsubscribe from program account change notifications.
    ///
    /// This method removes an active program subscription, stopping further notifications
    /// for the specified subscription ID. The monitoring task will automatically terminate
    /// when the subscription is removed.
    ///
    /// ## Parameters
    /// - `meta`: Optional WebSocket metadata containing connection information.
    /// - `subscription`: The subscription ID to remove, as returned by `programSubscribe`.
    ///
    /// ## Returns
    /// A `Result<bool>` indicating whether the unsubscription was successful:
    /// - `Ok(true)` if the subscription was successfully removed
    /// - `Err(Error)` with `InternalError` if the subscription map lock could not be acquired
    ///
    /// ## Example WebSocket Request
    /// ```json
    /// {
    ///   "jsonrpc": "2.0",
    ///   "id": 1,
    ///   "method": "programUnsubscribe",
    ///   "params": [24040]
    /// }
    /// ```
    ///
    /// ## Example WebSocket Response
    /// ```json
    /// {
    ///   "jsonrpc": "2.0",
    ///   "result": true,
    ///   "id": 1
    /// }
    /// ```
    ///
    /// ## Notes
    /// - Successfully unsubscribed connections will no longer receive program account notifications.
    /// - The monitoring task automatically detects subscription removal and terminates gracefully.
    /// - This method is thread-safe and can be called concurrently.
    ///
    /// ## See Also
    /// - `programSubscribe`: Create a program account change subscription
    #[pubsub(
        subscription = "programNotification",
        unsubscribe,
        name = "programUnsubscribe"
    )]
    fn program_unsubscribe(
        &self,
        meta: Option<Self::Metadata>,
        subscription: SubscriptionId,
    ) -> Result<bool>;

    /// Subscribe to tagged slot lifecycle notifications via WebSocket.
    ///
    /// This method streams [`SlotUpdate`] notifications produced by the
    /// underlying surfnet SVM whenever a slot advances through its
    /// lifecycle. The notification payload follows Solana's reference
    /// [`slotsUpdatesSubscribe`](https://solana.com/docs/rpc/websocket/slotsupdatessubscribe)
    /// wire format: a tagged enum serialized with `type` discriminator and
    /// camelCase variants (e.g. `"createdBank"`, `"frozen"`,
    /// `"optimisticConfirmation"`, `"root"`).
    ///
    /// ## Parameters
    /// - `meta`: WebSocket metadata containing RPC context and connection information.
    /// - `subscriber`: The subscription sink for sending slot update notifications to the client.
    ///
    /// ## Returns
    /// This method does not return a value directly. Instead, it establishes a continuous WebSocket
    /// subscription that streams `SlotUpdate` notifications to the subscriber whenever the slot
    /// advances through its lifecycle.
    ///
    /// ## Variants Emitted by Surfpool
    /// - `createdBank` – emitted when the simulator opens a new slot.
    /// - `frozen` – emitted once the previous slot has been confirmed,
    ///   carrying execution `stats`.
    /// - `optimisticConfirmation` – emitted alongside Geyser's `Confirmed`
    ///   slot-status update for the freshly confirmed slot.
    /// - `root` – emitted alongside Geyser's `Rooted` slot-status update.
    ///
    /// Surfpool has no gossip/shred layer, so the `firstShredReceived`,
    /// `completed`, and `dead` variants documented in the Solana reference
    /// are not produced by this implementation.
    ///
    /// ## Example WebSocket Request
    /// ```json
    /// {
    ///   "jsonrpc": "2.0",
    ///   "id": 1,
    ///   "method": "slotsUpdatesSubscribe"
    /// }
    /// ```
    ///
    /// ## Example WebSocket Response (Subscription Confirmation)
    /// ```json
    /// {
    ///   "jsonrpc": "2.0",
    ///   "result": 0,
    ///   "id": 1
    /// }
    /// ```
    ///
    /// ## Example WebSocket Notification (`frozen` variant)
    /// ```json
    /// {
    ///   "jsonrpc": "2.0",
    ///   "method": "slotsUpdatesNotification",
    ///   "params": {
    ///     "result": {
    ///       "type": "frozen",
    ///       "slot": 356,
    ///       "timestamp": 1774643712834,
    ///       "stats": {
    ///         "numTransactionEntries": 1,
    ///         "numSuccessfulTransactions": 1,
    ///         "numFailedTransactions": 0,
    ///         "maxTransactionsPerEntry": 1
    ///       }
    ///     },
    ///     "subscription": 4
    ///   }
    /// }
    /// ```
    ///
    /// ## Notes
    /// - The subscription remains active until explicitly unsubscribed or the connection is closed.
    /// - Notifications are delivered without an `RpcResponse` wrapper – the
    ///   tagged `SlotUpdate` value appears directly under `params.result`.
    /// - The `timestamp` field is a wall-clock millisecond Unix timestamp.
    /// - Each subscription runs in its own async task for optimal performance.
    ///
    /// ## See Also
    /// - [`slotsUpdatesUnsubscribe`]: Remove an active subscription
    /// - [`slotSubscribe`]: Subscribe to the simpler `SlotInfo` stream
    #[pubsub(
        subscription = "slotsUpdatesNotification",
        subscribe,
        name = "slotsUpdatesSubscribe"
    )]
    fn slots_updates_subscribe(
        &self,
        meta: Self::Metadata,
        subscriber: Subscriber<Arc<SlotUpdate>>,
    );

    /// Unsubscribe from tagged slot lifecycle notifications.
    ///
    /// This method removes an active `slotsUpdatesSubscribe` subscription,
    /// stopping further notifications for the specified subscription ID. The
    /// background monitoring task will detect the removal and terminate
    /// gracefully.
    ///
    /// ## Parameters
    /// - `meta`: Optional WebSocket metadata containing connection information.
    /// - `subscription`: The subscription ID to remove, as returned by `slotsUpdatesSubscribe`.
    ///
    /// ## Returns
    /// A `Result<bool>` indicating whether the unsubscription was successful:
    /// - `Ok(true)` if the subscription was successfully removed
    /// - `Err(Error)` with `InternalError` if the subscription map lock could not be acquired
    ///
    /// ## Example WebSocket Request
    /// ```json
    /// {
    ///   "jsonrpc": "2.0",
    ///   "id": 1,
    ///   "method": "slotsUpdatesUnsubscribe",
    ///   "params": [0]
    /// }
    /// ```
    ///
    /// ## Example WebSocket Response
    /// ```json
    /// {
    ///   "jsonrpc": "2.0",
    ///   "result": true,
    ///   "id": 1
    /// }
    /// ```
    ///
    /// ## See Also
    /// - `slotsUpdatesSubscribe`: Create a slots-updates subscription.
    #[pubsub(
        subscription = "slotsUpdatesNotification",
        unsubscribe,
        name = "slotsUpdatesUnsubscribe"
    )]
    fn slots_updates_unsubscribe(
        &self,
        meta: Option<Self::Metadata>,
        subscription: SubscriptionId,
    ) -> Result<bool>;

    /// Subscribe to blocks as they are confirmed or finalized: `"all"`, or
    /// `{"mentionsAccountOrProgram": <pubkey>}` for the blocks with a transaction that mentions
    /// it, carrying only those transactions. The commitment is `confirmed` or `finalized`
    /// (the default), and the block is encoded as `getBlock` does.
    #[pubsub(subscription = "blockNotification", subscribe, name = "blockSubscribe")]
    fn block_subscribe(
        &self,
        meta: Self::Metadata,
        subscriber: Subscriber<RpcResponse<RpcBlockUpdate>>,
        filter: RpcBlockSubscribeFilter,
        config: Option<RpcBlockSubscribeConfig>,
    );

    #[pubsub(
        subscription = "blockNotification",
        unsubscribe,
        name = "blockUnsubscribe"
    )]
    fn block_unsubscribe(
        &self,
        meta: Option<Self::Metadata>,
        subscription: SubscriptionId,
    ) -> Result<bool>;

    #[pubsub(subscription = "voteNotification", subscribe, name = "voteSubscribe")]
    fn vote_subscribe(&self, meta: Self::Metadata, subscriber: Subscriber<RpcResponse<()>>);

    #[pubsub(
        subscription = "voteNotification",
        unsubscribe,
        name = "voteUnsubscribe"
    )]
    fn vote_unsubscribe(
        &self,
        meta: Option<Self::Metadata>,
        subscription: SubscriptionId,
    ) -> Result<bool>;

    /// Subscribe to snapshot import notifications via WebSocket.
    ///
    /// This method allows clients to subscribe to real-time updates about snapshot import operations
    /// from a specific snapshot URL. The subscriber will receive notifications when the snapshot
    /// is being imported, including progress updates and completion status.
    ///
    /// ## Parameters
    /// - `meta`: WebSocket metadata containing RPC context and connection information.
    /// - `subscriber`: The subscription sink for sending snapshot import notifications to the client.
    /// - `snapshot_url`: The URL of the snapshot to import and monitor.
    ///
    /// ## Returns
    /// This method does not return a value directly. Instead, it establishes a continuous WebSocket
    /// subscription that will send `SnapshotImportNotification` notifications to the subscriber whenever
    /// the snapshot import operation status changes.
    ///
    /// ## Example WebSocket Request
    /// ```json
    /// {
    ///   "jsonrpc": "2.0",
    ///   "id": 1,
    ///   "method": "snapshotSubscribe",
    ///   "params": ["https://example.com/snapshot.json"]
    /// }
    /// ```
    ///
    /// ## Example WebSocket Response (Subscription Confirmation)
    /// ```json
    /// {
    ///   "jsonrpc": "2.0",
    ///   "result": 12345,
    ///   "id": 1
    /// }
    /// ```
    ///
    /// ## Example WebSocket Notification
    /// ```json
    /// {
    ///   "jsonrpc": "2.0",
    ///   "method": "snapshotNotification",
    ///   "params": {
    ///     "result": {
    ///       "snapshotId": "snapshot_20240107_123456",
    ///       "status": "InProgress",
    ///       "accountsLoaded": 1500,
    ///       "totalAccounts": 3000,
    ///       "error": null
    ///     },
    ///     "subscription": 12345
    ///   }
    /// }
    /// ```
    ///
    /// ## Notes
    /// - The subscription remains active until explicitly unsubscribed or the connection is closed.
    /// - Multiple clients can subscribe to different snapshot notifications simultaneously.
    /// - The snapshot URL must be accessible and contain a valid snapshot format.
    /// - Each subscription runs in its own async task for optimal performance.
    ///
    /// ## See Also
    /// - `snapshotUnsubscribe`: Remove an active snapshot subscription
    #[pubsub(
        subscription = "snapshotNotification",
        subscribe,
        name = "snapshotSubscribe"
    )]
    fn snapshot_subscribe(
        &self,
        meta: Self::Metadata,
        subscriber: Subscriber<crate::surfnet::SnapshotImportNotification>,
        snapshot_url: String,
    );

    /// Unsubscribe from snapshot import notifications.
    ///
    /// This method removes an active snapshot subscription, stopping further notifications
    /// for the specified subscription ID.
    ///
    /// ## Parameters
    /// - `meta`: Optional WebSocket metadata containing connection information.
    /// - `subscription`: The subscription ID to remove, as returned by `snapshotSubscribe`.
    ///
    /// ## Returns
    /// A `Result<bool>` indicating whether the unsubscription was successful:
    /// - `Ok(true)` if the subscription was successfully removed
    /// - `Err(Error)` with `InvalidParams` if the subscription ID doesn't exist
    ///
    /// ## Example WebSocket Request
    /// ```json
    /// {
    ///   "jsonrpc": "2.0",
    ///   "id": 1,
    ///   "method": "snapshotUnsubscribe",
    ///   "params": [12345]
    /// }
    /// ```
    ///
    /// ## Example WebSocket Response
    /// ```json
    /// {
    ///   "jsonrpc": "2.0",
    ///   "result": true,
    ///   "id": 1
    /// }
    /// ```
    ///
    /// ## Notes
    /// - Attempting to unsubscribe from a non-existent subscription will return an error.
    /// - Successfully unsubscribed connections will no longer receive snapshot notifications.
    /// - This method is thread-safe and can be called concurrently.
    ///
    /// ## See Also
    /// - `snapshotSubscribe`: Create a snapshot import subscription
    #[pubsub(
        subscription = "snapshotNotification",
        unsubscribe,
        name = "snapshotUnsubscribe"
    )]
    fn snapshot_unsubscribe(
        &self,
        meta: Option<Self::Metadata>,
        subscription: SubscriptionId,
    ) -> Result<bool>;
}

/// WebSocket RPC server implementation for Surfpool.
///
/// This struct manages WebSocket subscriptions for both signature status updates
/// and account change notifications in the Surfpool environment. It provides a complete
/// WebSocket RPC interface that allows clients to subscribe to real-time updates
/// from the Solana Virtual Machine (SVM) and handles the lifecycle of WebSocket connections.
///
/// ## Fields
/// - `uid`: Atomic counter for generating unique subscription IDs across all subscription types.
/// - `signature_subscription_map`: Thread-safe HashMap containing active signature subscriptions, mapping subscription IDs to their notification sinks.
/// - `account_subscription_map`: Thread-safe HashMap containing active account subscriptions, mapping subscription IDs to their notification sinks.
/// - `program_subscription_map`: Thread-safe HashMap containing active program subscriptions, mapping subscription IDs to their notification sinks.
/// - `slot_subscription_map`: Thread-safe HashMap containing active slot subscriptions, mapping subscription IDs to their notification sinks.
/// - `slots_updates_subscription_map`: Thread-safe HashMap containing active fine-grained slot-lifecycle subscriptions (`slotsUpdatesSubscribe`), mapping subscription IDs to their `SlotUpdate` notification sinks.
/// - `logs_subscription_map`: Thread-safe HashMap containing active logs subscriptions, mapping subscription IDs to their notification sinks.
/// - `snapshot_subscription_map`: Thread-safe HashMap containing active snapshot-import subscriptions, mapping subscription IDs to their notification sinks.
/// - `tokio_handle`: Runtime handle for spawning asynchronous subscription monitoring tasks.
///
/// ## Features
/// - **Concurrent Subscriptions**: Supports multiple simultaneous subscriptions without blocking.
/// - **Thread Safety**: All subscription management operations are thread-safe using RwLock.
/// - **Automatic Cleanup**: Subscriptions are automatically cleaned up when completed or unsubscribed.
/// - **Efficient Monitoring**: Each subscription runs in its own async task for optimal performance.
/// - **Real-time Updates**: Provides immediate notifications when monitored conditions are met.
///
/// ## Usage
/// This struct implements the `Rpc` trait and is typically used as part of a larger
/// WebSocket server infrastructure to provide real-time blockchain data to clients.
///
/// ## Notes
/// - Each subscription is assigned a unique numeric ID for tracking and management.
/// - The struct maintains separate maps for different subscription types to optimize performance.
/// - All async operations are managed through the provided Tokio runtime handle.
///
/// ## See Also
/// - `Rpc`: The trait interface this struct implements
/// - `RpcAccountSubscribeConfig`: Configuration options for account subscriptions
pub struct SurfpoolWsRpc {
    pub uid: atomic::AtomicUsize,
    pub signature_subscription_map:
        Arc<RwLock<HashMap<SubscriptionId, Sink<RpcResponse<RpcSignatureResult>>>>>,
    pub account_subscription_map:
        Arc<RwLock<HashMap<SubscriptionId, Sink<RpcResponse<UiAccount>>>>>,
    pub program_subscription_map:
        Arc<RwLock<HashMap<SubscriptionId, Sink<RpcResponse<RpcKeyedAccount>>>>>,
    pub slot_subscription_map: Arc<RwLock<HashMap<SubscriptionId, Sink<SlotInfo>>>>,
    pub slots_updates_subscription_map: Arc<RwLock<HashMap<SubscriptionId, Sink<Arc<SlotUpdate>>>>>,
    pub logs_subscription_map:
        Arc<RwLock<HashMap<SubscriptionId, Sink<RpcResponse<RpcLogsResponse>>>>>,
    pub block_subscription_map:
        Arc<RwLock<HashMap<SubscriptionId, Sink<RpcResponse<RpcBlockUpdate>>>>>,
    pub snapshot_subscription_map:
        Arc<RwLock<HashMap<SubscriptionId, Sink<crate::surfnet::SnapshotImportNotification>>>>,
    pub tokio_handle: tokio::runtime::Handle,
}

impl SurfpoolWsRpc {
    /// Send the one notification a signature subscription is allowed to produce and remove its
    /// sink from the active subscription map.
    fn notify_signature_subscriber(
        active: &Arc<RwLock<HashMap<SubscriptionId, Sink<RpcResponse<RpcSignatureResult>>>>>,
        sub_id: &SubscriptionId,
        subscription_type: &SignatureSubscriptionType,
        slot: u64,
        err: Option<solana_transaction_error::TransactionError>,
        is_received_event: bool,
    ) -> bool {
        let Ok(mut guard) = active.write() else {
            log::error!("Failed to acquire write lock on signature_subscription_map");
            return false;
        };

        let Some(sink) = guard.remove(sub_id) else {
            return false;
        };

        let result = match (subscription_type, is_received_event) {
            (SignatureSubscriptionType::Received, true) => sink.notify(Ok(notification(
                slot,
                RpcSignatureResult::ReceivedSignature(ReceivedSignatureResult::ReceivedSignature),
            ))),
            _ => sink.notify(Ok(notification(
                slot,
                RpcSignatureResult::ProcessedSignature(ProcessedSignatureResult {
                    err: err.map(Into::into),
                }),
            ))),
        };

        if let Err(error) = result {
            log::error!("Failed to notify client about signature update: {error}");
            return false;
        }

        true
    }

    /// The error Agave returns when an unsubscribe names an unknown subscription.
    fn invalid_subscription_id_error() -> Error {
        Error {
            code: ErrorCode::InvalidParams,
            message: "Invalid subscription id.".into(),
            data: None,
        }
    }

    /// Removes `subscription` from `active` and returns `true` only when it existed,
    /// as Agave's `RpcSolPubSubImpl::unsubscribe` does.
    fn unsubscribe<T>(
        active: &Arc<RwLock<HashMap<SubscriptionId, T>>>,
        map_name: &str,
        subscription: SubscriptionId,
    ) -> Result<bool> {
        let Ok(mut guard) = active.write() else {
            log::error!("Failed to acquire write lock on {map_name}");
            return Err(Error::internal_error());
        };
        if guard.remove(&subscription).is_some() {
            Ok(true)
        } else {
            Err(Self::invalid_subscription_id_error())
        }
    }
}

impl Rpc for SurfpoolWsRpc {
    type Metadata = Option<SurfpoolWebsocketMeta>;

    /// Implementation of signature subscription for WebSocket clients.
    ///
    /// This method handles the complete lifecycle of signature subscriptions:
    /// 1. Validates the provided signature string format
    /// 2. Determines the subscription type (received vs commitment-based)
    /// 3. Checks if the transaction already exists in the desired state
    /// 4. If found and confirmed, immediately notifies the subscriber
    /// 5. Otherwise, sets up a continuous monitoring loop
    /// 6. Spawns an async task to handle ongoing subscription management
    ///
    /// # Error Handling
    /// - Rejects subscription with `InvalidParams` for malformed signatures
    /// - Handles RPC context retrieval failures
    /// - Manages subscription cleanup on completion or failure
    ///
    /// # Concurrency
    /// Each subscription runs in its own async task, allowing multiple
    /// concurrent subscriptions without blocking each other.
    fn signature_subscribe(
        &self,
        meta: Self::Metadata,
        subscriber: Subscriber<RpcResponse<RpcSignatureResult>>,
        signature_str: String,
        config: Option<RpcSignatureSubscribeConfig>,
    ) {
        let _ = meta
            .as_ref()
            .map(|m| m.log_debug("Websocket 'signature_subscribe' connection established"));

        let signature = match Signature::from_str(&signature_str) {
            Ok(sig) => sig,
            Err(_) => {
                let error = Error {
                    code: ErrorCode::InvalidParams,
                    message: "Invalid signature format.".into(),
                    data: None,
                };
                if let Err(e) = subscriber.reject(error.clone()) {
                    log::error!("Failed to reject subscriber: {:?}", e);
                }
                return;
            }
        };
        let config = config.unwrap_or_default();
        let rpc_transaction_config = RpcTransactionConfig {
            encoding: Some(UiTransactionEncoding::Json),
            commitment: config.commitment,
            max_supported_transaction_version: Some(MAX_SUPPORTED_TRANSACTION_VERSION),
        };

        let subscription_type = if config.enable_received_notification.unwrap_or(false) {
            SignatureSubscriptionType::Received
        } else {
            SignatureSubscriptionType::Commitment(config.commitment.unwrap_or_default().commitment)
        };

        let id = self.uid.fetch_add(1, atomic::Ordering::SeqCst);
        let sub_id = SubscriptionId::Number(id as u64);
        let sink = match subscriber.assign_id(sub_id.clone()) {
            Ok(sink) => sink,
            Err(e) => {
                log::error!("Failed to assign subscription ID: {:?}", e);
                return;
            }
        };
        let active = Arc::clone(&self.signature_subscription_map);
        let meta = meta.clone();
        self.tokio_handle.spawn(async move {
            if let Ok(mut guard) = active.write() {
                guard.insert(sub_id.clone(), sink);
            } else {
                log::error!("Failed to acquire write lock on signature_subscription_map");
                return;
            }

            let SurfnetRpcContext {
                svm_locker,
                remote_ctx,
            } = match meta.get_rpc_context(()) {
                Ok(res) => res,
                Err(e) => {
                    log::error!("Failed to get RPC context: {:?}", e);
                    if let Ok(mut guard) = active.write() {
                        if let Some(sink) = guard.remove(&sub_id) {
                            if let Err(e) = sink.notify(Err(e.into())) {
                                log::error!("Failed to notify client about RPC context error: {e}");
                            }
                        }
                    }
                    return;
                }
            };
            // Check local history first. A remote miss can take arbitrarily long, so it must not
            // be part of the window between the final local check and receiver registration.
            let local_tx_result =
                match svm_locker.get_transaction_local(&signature, &rpc_transaction_config) {
                    Ok(res) => res,
                    Err(e) => {
                        if let Ok(mut guard) = active.write() {
                            if let Some(sink) = guard.remove(&sub_id) {
                                let _ = sink.notify(Err(e.into()));
                            }
                        }
                        return;
                    }
                };

            // Preserve the historical remote lookup for signatures that were not executed
            // locally. Its result is intentionally not inserted into the SVM.
            let tx_result = if local_tx_result.is_none() {
                match remote_ctx.as_ref() {
                    Some((remote_client, _)) => {
                        remote_client
                            .get_transaction(
                                signature,
                                rpc_transaction_config.clone(),
                                svm_locker.get_latest_absolute_slot(),
                                svm_locker.with_svm_reader(|svm| {
                                    svm.slot_for_commitment(&CommitmentConfig::finalized())
                                }),
                            )
                            .await
                    }
                    None => local_tx_result,
                }
            } else {
                local_tx_result
            };

            if let GetTransactionResult::FoundTransaction(_, _, tx) = tx_result {
                if tx
                    .confirmation_status
                    .is_some_and(|status| subscription_type.is_satisfied_by(status))
                {
                    Self::notify_signature_subscriber(
                        &active,
                        &sub_id,
                        &subscription_type,
                        tx.slot,
                        tx.err,
                        false,
                    );
                    return;
                }
            }

            // Check local status and install the receiver while holding one SVM write lock. A
            // locally committed transaction therefore cannot be missed after a remote miss.
            let rx = match svm_locker
                .get_local_signature_status_or_subscribe(&signature, subscription_type.clone())
            {
                Ok(LocalSignatureStatusOrSubscription::Status(status)) => {
                    Self::notify_signature_subscriber(
                        &active,
                        &sub_id,
                        &subscription_type,
                        status.slot,
                        status.err,
                        false,
                    );
                    return;
                }
                Ok(LocalSignatureStatusOrSubscription::Subscription(rx)) => rx,
                Err(error) => {
                    if let Ok(mut guard) = active.write() {
                        if let Some(sink) = guard.remove(&sub_id) {
                            let _ = sink.notify(Err(error.into()));
                        }
                    }
                    return;
                }
            };
            let wake = svm_locker.subscription_wake();

            loop {
                let (slot, some_err) = match recv_within(&rx, &wake, SUBSCRIPTION_RECHECK).await {
                    Ok(msg) => msg,
                    Err(e) => {
                        match e {
                            TryRecvError::Empty => {
                                // no update yet, continue
                                continue;
                            }
                            TryRecvError::Disconnected => {
                                warn!(
                                    "Signature subscription channel closed for sub id {:?}",
                                    sub_id
                                );
                                // channel closed, exit loop
                                break;
                            }
                        }
                    }
                };

                Self::notify_signature_subscriber(
                    &active,
                    &sub_id,
                    &subscription_type,
                    slot,
                    some_err,
                    true,
                );
                break;
            }
        });
    }

    /// Implementation of signature unsubscription for WebSocket clients.
    ///
    /// This method removes an active signature subscription from the internal
    /// tracking maps, effectively stopping further notifications for that subscription.
    ///
    /// # Implementation Details
    /// - Attempts to remove the subscription from the active subscriptions map
    /// - Returns success if the subscription existed and was removed
    /// - Returns an error if the subscription ID was not found
    ///
    /// # Thread Safety
    /// Uses write locks to ensure thread-safe removal from the subscription map.
    fn signature_unsubscribe(
        &self,
        _meta: Option<Self::Metadata>,
        subscription: SubscriptionId,
    ) -> Result<bool> {
        Self::unsubscribe(
            &self.signature_subscription_map,
            "signature_subscription_map",
            subscription,
        )
    }

    /// Implementation of account subscription for WebSocket clients.
    ///
    /// This method handles the complete lifecycle of account subscriptions:
    /// 1. Validates the provided public key string format
    /// 2. Parses the subscription configuration (commitment and encoding)
    /// 3. Generates a unique subscription ID and assigns it to the subscriber
    /// 4. Spawns an async task to continuously monitor account changes
    /// 5. Sends notifications whenever the account state changes
    ///
    /// # Monitoring Loop
    /// The spawned task runs a continuous loop that:
    /// - Checks if the subscription is still active (not unsubscribed)
    /// - Polls for account updates from the SVM
    /// - Sends notifications to the subscriber when changes occur
    /// - Automatically terminates when the subscription is removed
    ///
    /// # Error Handling
    /// - Rejects subscription with `InvalidParams` for malformed public keys
    /// - Handles encoding configuration for account data serialization
    /// - Manages subscription cleanup through the monitoring loop
    ///
    /// # Performance
    /// Uses efficient polling with minimal CPU overhead and automatic
    /// cleanup when subscriptions are no longer needed.
    fn account_subscribe(
        &self,
        meta: Self::Metadata,
        subscriber: Subscriber<RpcResponse<UiAccount>>,
        pubkey_str: String,
        config: Option<RpcAccountSubscribeConfig>,
    ) {
        let _ = meta
            .as_ref()
            .map(|m| m.log_debug("Websocket 'account_subscribe' connection established"));

        let pubkey = match Pubkey::from_str(&pubkey_str) {
            Ok(pk) => pk,
            Err(_) => {
                let error = Error {
                    code: ErrorCode::InvalidParams,
                    message: "Invalid pubkey format.".into(),
                    data: None,
                };
                if subscriber.reject(error.clone()).is_err() {
                    log::error!("Failed to reject subscriber for invalid pubkey format.");
                }
                return;
            }
        };

        let config = config.unwrap_or(RpcAccountSubscribeConfig {
            commitment: None,
            encoding: None,
        });
        let commitment = config.commitment.unwrap_or_default();

        let id = self.uid.fetch_add(1, atomic::Ordering::SeqCst);
        let sub_id = SubscriptionId::Number(id as u64);
        let sink = match subscriber.assign_id(sub_id.clone()) {
            Ok(sink) => sink,
            Err(e) => {
                log::error!("Failed to assign subscription ID: {:?}", e);
                return;
            }
        };

        let account_active = Arc::clone(&self.account_subscription_map);
        let meta = meta.clone();
        let svm_locker = match meta.get_svm_locker() {
            Ok(locker) => locker,
            Err(e) => {
                log::error!("Failed to get SVM locker for account subscription: {e}");
                if let Err(e) = sink.notify(Err(e.into())) {
                    log::error!(
                        "Failed to send error notification to client for SVM locker failure: {e}"
                    );
                }
                return;
            }
        };
        self.tokio_handle.spawn(async move {
            if let Ok(mut guard) = account_active.write() {
                guard.insert(sub_id.clone(), sink);
            } else {
                log::error!("Failed to acquire write lock on account_subscription_map");
                return;
            }

            // subscribe to account updates
            let rx = svm_locker.subscribe_for_account_updates(&pubkey, config.encoding);
            let wake = svm_locker.subscription_wake();
            // Queue updates below the requested commitment until that commitment is met.
            let mut pending: VecDeque<(Slot, UiAccount)> = VecDeque::new();
            let mut network_generation =
                svm_locker.with_svm_reader(|svm| svm.network_generation());

            loop {
                // if the subscription has been removed, break the loop
                if let Ok(guard) = account_active.read() {
                    if guard.get(&sub_id).is_none() {
                        break;
                    }
                } else {
                    log::error!("Failed to acquire read lock on account_subscription_map");
                    break;
                }

                let current_generation =
                    svm_locker.with_svm_reader(|svm| svm.network_generation());
                if current_generation != network_generation {
                    // A network reset started a new run. Drop updates from the old run.
                    pending.clear();
                    network_generation = current_generation;
                }

                if let Ok(update) = recv_within(&rx, &wake, SUBSCRIPTION_RECHECK).await {
                    let current_generation =
                        svm_locker.with_svm_reader(|svm| svm.network_generation());
                    if current_generation != network_generation {
                        pending.clear();
                        network_generation = current_generation;
                    }
                    let latest_slot =
                        svm_locker.with_svm_reader(|svm| svm.get_latest_absolute_slot());
                    if update.0 > latest_slot {
                        // An update sent before a network reset can still be in the channel.
                        continue;
                    }
                    if pending.back().is_some_and(|(slot, _)| *slot == update.0) {
                        if let Some(back) = pending.back_mut() {
                            *back = update;
                        }
                    } else {
                        if pending.len() >= MAX_PENDING_UPDATES {
                            log::error!(
                                "Closing account subscription {sub_id:?}: waiting update queue is full"
                            );
                            let sink = account_active
                                .write()
                                .ok()
                                .and_then(|mut guard| guard.remove(&sub_id));
                            if let Some(sink) = sink {
                                let _ = sink.notify(Err(Error {
                                    code: ErrorCode::InternalError,
                                    message: "Subscription update queue overflow".into(),
                                    data: None,
                                }));
                            }
                            return;
                        }
                        pending.push_back(update);
                    }
                }

                let committed_slot =
                    svm_locker.with_svm_reader(|svm| svm.slot_for_commitment(&commitment));
                let mut ready = Vec::new();
                let mut still_waiting = VecDeque::new();
                for entry in std::mem::take(&mut pending) {
                    if entry.0 <= committed_slot {
                        ready.push(entry);
                    } else {
                        still_waiting.push_back(entry);
                    }
                }
                pending = still_waiting;
                for (slot, ui_account) in ready {
                    let Ok(guard) = account_active.read() else {
                        log::error!("Failed to acquire read lock on account_subscription_map");
                        return;
                    };

                    let Some(sink) = guard.get(&sub_id) else {
                        log::error!("Failed to get sink for subscription ID");
                        return;
                    };

                    if let Err(e) = sink.notify(Ok(notification(slot, ui_account))) {
                        log::error!("Failed to notify client about account update: {e}");
                        return;
                    }
                }
            }
        });
    }

    /// Implementation of account unsubscription for WebSocket clients.
    ///
    /// This method removes an active account subscription from the internal
    /// tracking maps, effectively stopping further notifications for that subscription.
    /// The monitoring loop in the corresponding subscription task will detect this
    /// removal and automatically terminate.
    ///
    /// # Implementation Details
    /// - Attempts to remove the subscription from the account subscriptions map
    /// - Returns success if the subscription existed and was removed
    /// - Returns an error if the subscription ID was not found
    /// - The removal triggers automatic cleanup of the monitoring task
    ///
    /// # Thread Safety
    /// Uses write locks to ensure thread-safe removal from the subscription map.
    /// The monitoring task uses read locks to check subscription status, creating
    /// a clean synchronization pattern.
    fn account_unsubscribe(
        &self,
        _meta: Option<Self::Metadata>,
        subscription: SubscriptionId,
    ) -> Result<bool> {
        Self::unsubscribe(
            &self.account_subscription_map,
            "account_subscription_map",
            subscription,
        )
    }

    fn slot_subscribe(&self, meta: Self::Metadata, subscriber: Subscriber<SlotInfo>) {
        let _ = meta
            .as_ref()
            .map(|m| m.log_debug("Websocket 'slot_subscribe' connection established"));

        let id = self.uid.fetch_add(1, atomic::Ordering::SeqCst);
        let sub_id = SubscriptionId::Number(id as u64);
        let sink = match subscriber.assign_id(sub_id.clone()) {
            Ok(sink) => sink,
            Err(e) => {
                log::error!("Failed to assign subscription ID: {:?}", e);
                return;
            }
        };

        let slot_active = Arc::clone(&self.slot_subscription_map);
        let meta = meta.clone();

        let svm_locker = match meta.get_svm_locker() {
            Ok(locker) => locker,
            Err(e) => {
                log::error!("Failed to get SVM locker for slot subscription: {e}");
                if let Err(e) = sink.notify(Err(e.into())) {
                    log::error!(
                        "Failed to send error notification to client for SVM locker failure: {e}"
                    );
                }
                return;
            }
        };

        self.tokio_handle.spawn(async move {
            if let Ok(mut guard) = slot_active.write() {
                guard.insert(sub_id.clone(), sink);
            } else {
                log::error!("Failed to acquire write lock on slot_subscription_map");
                return;
            }

            let rx = svm_locker.subscribe_for_slot_updates();
            let wake = svm_locker.subscription_wake();

            loop {
                // if the subscription has been removed, break the loop
                if let Ok(guard) = slot_active.read() {
                    if guard.get(&sub_id).is_none() {
                        break;
                    }
                } else {
                    log::error!("Failed to acquire read lock on slot_subscription_map");
                    break;
                }

                let Ok(slot_info) = recv_within(&rx, &wake, SUBSCRIPTION_RECHECK).await else {
                    continue;
                };

                let Ok(guard) = slot_active.read() else {
                    log::error!("Failed to acquire read lock on slots_subscription_map");
                    break;
                };

                let Some(sink) = guard.get(&sub_id) else {
                    log::error!("Failed to get sink for subscription ID");
                    break;
                };

                if let Err(e) = sink.notify(Ok(slot_info)) {
                    log::error!("Failed to notify client about slots update: {e}");
                    break;
                }
            }
        });
    }

    fn slot_unsubscribe(
        &self,
        _meta: Option<Self::Metadata>,
        subscription: SubscriptionId,
    ) -> Result<bool> {
        Self::unsubscribe(
            &self.slot_subscription_map,
            "slot_subscription_map",
            subscription,
        )
    }

    fn logs_subscribe(
        &self,
        meta: Self::Metadata,
        subscriber: Subscriber<RpcResponse<RpcLogsResponse>>,
        mentions: Option<RpcTransactionLogsFilter>,
        commitment: Option<CommitmentConfig>,
    ) {
        let _ = meta
            .as_ref()
            .map(|m| m.log_debug("Websocket 'logs_subscribe' connection established"));

        let id = self.uid.fetch_add(1, atomic::Ordering::SeqCst);
        let sub_id = SubscriptionId::Number(id as u64);
        let sink = match subscriber.assign_id(sub_id.clone()) {
            Ok(sink) => sink,
            Err(e) => {
                log::error!("Failed to assign subscription ID: {:?}", e);
                return;
            }
        };

        let mentions = mentions.unwrap_or(RpcTransactionLogsFilter::All);
        let commitment = commitment.unwrap_or_default().commitment;

        let logs_active = Arc::clone(&self.logs_subscription_map);
        let meta = meta.clone();

        let svm_locker = match meta.get_svm_locker() {
            Ok(locker) => locker,
            Err(e) => {
                log::error!("Failed to get SVM locker for slot subscription: {e}");
                if let Err(e) = sink.notify(Err(e.into())) {
                    log::error!(
                        "Failed to send error notification to client for SVM locker failure: {e}"
                    );
                }
                return;
            }
        };

        self.tokio_handle.spawn(async move {
            if let Ok(mut guard) = logs_active.write() {
                guard.insert(sub_id.clone(), sink);
            } else {
                log::error!("Failed to acquire write lock on slot_subscription_map");
                return;
            }

            let rx = svm_locker.subscribe_for_logs_updates(&commitment, &mentions);
            let wake = svm_locker.subscription_wake();

            loop {
                // if the subscription has been removed, break the loop
                if let Ok(guard) = logs_active.read() {
                    if guard.get(&sub_id).is_none() {
                        break;
                    }
                } else {
                    log::error!("Failed to acquire read lock on slot_subscription_map");
                    break;
                }

                let Ok((slot, value)) = recv_within(&rx, &wake, SUBSCRIPTION_RECHECK).await else {
                    continue;
                };

                let Ok(guard) = logs_active.read() else {
                    log::error!("Failed to acquire read lock on logs_subscription_map");
                    break;
                };

                let Some(sink) = guard.get(&sub_id) else {
                    log::error!("Failed to get sink for subscription ID");
                    break;
                };

                if let Err(e) = sink.notify(Ok(notification(slot, value))) {
                    log::error!("Failed to notify client about logs update: {e}");
                    break;
                }
            }

            // The SVM keeps the sender until it is pruned; drop the receiver first so
            // an unsubscribed client does not leave its entry behind.
            drop(rx);
            svm_locker.with_svm_writer(|svm| svm.prune_logs_subscriptions());
        });
    }

    fn logs_unsubscribe(
        &self,
        _meta: Option<Self::Metadata>,
        subscription: SubscriptionId,
    ) -> Result<bool> {
        Self::unsubscribe(
            &self.logs_subscription_map,
            "logs_subscription_map",
            subscription,
        )
    }

    fn root_subscribe(&self, meta: Self::Metadata, _subscriber: Subscriber<RpcResponse<()>>) {
        let _ = meta
            .as_ref()
            .map(|m| m.log_warn("Websocket method 'root_subscribe' is uninmplemented"));
    }

    fn root_unsubscribe(
        &self,
        _meta: Option<Self::Metadata>,
        _subscription: SubscriptionId,
    ) -> Result<bool> {
        // rootSubscribe is unimplemented, so no root subscription id can exist.
        Err(Self::invalid_subscription_id_error())
    }

    /// Implementation of program subscription for WebSocket clients.
    ///
    /// This method handles the complete lifecycle of program subscriptions:
    /// 1. Validates the provided program public key string format
    /// 2. Parses the subscription configuration (commitment, encoding, and filters)
    /// 3. Generates a unique subscription ID and assigns it to the subscriber
    /// 4. Spawns an async task to continuously monitor account changes for the program
    /// 5. Sends notifications whenever an account owned by the program changes and matches filters
    ///
    /// # Monitoring Loop
    /// The spawned task runs a continuous loop that:
    /// - Checks if the subscription is still active (not unsubscribed)
    /// - Polls for program account updates from the SVM
    /// - Applies configured filters (dataSize, memcmp) before notifying
    /// - Sends `RpcKeyedAccount` notifications (including account pubkey) to the subscriber
    /// - Automatically terminates when the subscription is removed
    ///
    /// # Error Handling
    /// - Rejects subscription with `InvalidParams` for malformed public keys
    /// - Handles encoding configuration for account data serialization
    /// - Manages subscription cleanup through the monitoring loop
    ///
    /// # Performance
    /// Uses efficient polling with minimal CPU overhead and automatic
    /// cleanup when subscriptions are no longer needed.
    fn program_subscribe(
        &self,
        meta: Self::Metadata,
        subscriber: Subscriber<RpcResponse<RpcKeyedAccount>>,
        pubkey_str: String,
        config: Option<RpcProgramSubscribeConfig>,
    ) {
        let _ = meta
            .as_ref()
            .map(|m| m.log_debug("Websocket 'program_subscribe' connection established"));

        let program_id = match Pubkey::from_str(&pubkey_str) {
            Ok(pk) => pk,
            Err(_) => {
                let error = Error {
                    code: ErrorCode::InvalidParams,
                    message: "Invalid pubkey format.".into(),
                    data: None,
                };
                if subscriber.reject(error.clone()).is_err() {
                    log::error!("Failed to reject subscriber for invalid pubkey format.");
                }
                return;
            }
        };

        let mut config = config.unwrap_or_default();
        if let Some(filters) = config.filters.as_mut() {
            if let Err(error) = verify_filters(filters) {
                if subscriber.reject(error).is_err() {
                    log::error!("Failed to reject subscriber for invalid filters.");
                }
                return;
            }
            optimize_filters(filters);
        }
        let commitment = config.commitment.unwrap_or_default();

        let id = self.uid.fetch_add(1, atomic::Ordering::SeqCst);
        let sub_id = SubscriptionId::Number(id as u64);
        let sink = match subscriber.assign_id(sub_id.clone()) {
            Ok(sink) => sink,
            Err(e) => {
                log::error!("Failed to assign subscription ID: {:?}", e);
                return;
            }
        };

        let program_active = Arc::clone(&self.program_subscription_map);
        let meta = meta.clone();
        let svm_locker = match meta.get_svm_locker() {
            Ok(locker) => locker,
            Err(e) => {
                log::error!("Failed to get SVM locker for program subscription: {e}");
                if let Err(e) = sink.notify(Err(e.into())) {
                    log::error!(
                        "Failed to send error notification to client for SVM locker failure: {e}"
                    );
                }
                return;
            }
        };
        self.tokio_handle.spawn(async move {
            if let Ok(mut guard) = program_active.write() {
                guard.insert(sub_id.clone(), sink);
            } else {
                log::error!("Failed to acquire write lock on program_subscription_map");
                return;
            }

            let rx = svm_locker.subscribe_for_program_updates(
                &program_id,
                config.encoding,
                config.filters,
            );
            let wake = svm_locker.subscription_wake();
            // Queue updates below the requested commitment until that commitment is met.
            let mut pending: VecDeque<(Slot, RpcKeyedAccount)> = VecDeque::new();
            let mut network_generation =
                svm_locker.with_svm_reader(|svm| svm.network_generation());

            loop {
                // if the subscription has been removed, break the loop
                if let Ok(guard) = program_active.read() {
                    if guard.get(&sub_id).is_none() {
                        break;
                    }
                } else {
                    log::error!("Failed to acquire read lock on program_subscription_map");
                    break;
                }

                let current_generation =
                    svm_locker.with_svm_reader(|svm| svm.network_generation());
                if current_generation != network_generation {
                    // A network reset started a new run. Drop updates from the old run.
                    pending.clear();
                    network_generation = current_generation;
                }

                if let Ok(update) = recv_within(&rx, &wake, SUBSCRIPTION_RECHECK).await {
                    let current_generation =
                        svm_locker.with_svm_reader(|svm| svm.network_generation());
                    if current_generation != network_generation {
                        pending.clear();
                        network_generation = current_generation;
                    }
                    let latest_slot =
                        svm_locker.with_svm_reader(|svm| svm.get_latest_absolute_slot());
                    if update.0 > latest_slot {
                        // An update sent before a network reset can still be in the channel.
                        continue;
                    }
                    let same_account_same_slot = pending.back().is_some_and(|(slot, keyed)| {
                        *slot == update.0 && keyed.pubkey == update.1.pubkey
                    });
                    if same_account_same_slot {
                        if let Some(back) = pending.back_mut() {
                            *back = update;
                        }
                    } else {
                        if pending.len() >= MAX_PENDING_UPDATES {
                            log::error!(
                                "Closing program subscription {sub_id:?}: waiting update queue is full"
                            );
                            let sink = program_active
                                .write()
                                .ok()
                                .and_then(|mut guard| guard.remove(&sub_id));
                            if let Some(sink) = sink {
                                let _ = sink.notify(Err(Error {
                                    code: ErrorCode::InternalError,
                                    message: "Subscription update queue overflow".into(),
                                    data: None,
                                }));
                            }
                            return;
                        }
                        pending.push_back(update);
                    }
                }

                let committed_slot =
                    svm_locker.with_svm_reader(|svm| svm.slot_for_commitment(&commitment));
                let mut ready = Vec::new();
                let mut still_waiting = VecDeque::new();
                for entry in std::mem::take(&mut pending) {
                    if entry.0 <= committed_slot {
                        ready.push(entry);
                    } else {
                        still_waiting.push_back(entry);
                    }
                }
                pending = still_waiting;
                for (slot, keyed_account) in ready {
                    let Ok(guard) = program_active.read() else {
                        log::error!("Failed to acquire read lock on program_subscription_map");
                        return;
                    };

                    let Some(sink) = guard.get(&sub_id) else {
                        log::error!("Failed to get sink for subscription ID");
                        return;
                    };

                    if let Err(e) = sink.notify(Ok(notification(slot, keyed_account))) {
                        log::error!("Failed to notify client about program account update: {e}");
                        return;
                    }
                }
            }
        });
    }

    /// Implementation of program unsubscription for WebSocket clients.
    ///
    /// This method removes an active program subscription from the internal
    /// tracking maps, effectively stopping further notifications for that subscription.
    /// The monitoring loop in the corresponding subscription task will detect this
    /// removal and automatically terminate.
    ///
    /// # Implementation Details
    /// - Attempts to remove the subscription from the program subscriptions map
    /// - Returns success if the subscription existed and was removed
    /// - Returns an error if the lock could not be acquired
    /// - The removal triggers automatic cleanup of the monitoring task
    ///
    /// # Thread Safety
    /// Uses write locks to ensure thread-safe removal from the subscription map.
    /// The monitoring task uses read locks to check subscription status, creating
    /// a clean synchronization pattern.
    fn program_unsubscribe(
        &self,
        _meta: Option<Self::Metadata>,
        subscription: SubscriptionId,
    ) -> Result<bool> {
        Self::unsubscribe(
            &self.program_subscription_map,
            "program_subscription_map",
            subscription,
        )
    }

    fn slots_updates_subscribe(
        &self,
        meta: Self::Metadata,
        subscriber: Subscriber<Arc<SlotUpdate>>,
    ) {
        let _ = meta
            .as_ref()
            .map(|m| m.log_debug("Websocket 'slots_updates_subscribe' connection established"));

        let id = self.uid.fetch_add(1, atomic::Ordering::SeqCst);
        let sub_id = SubscriptionId::Number(id as u64);
        let sink = match subscriber.assign_id(sub_id.clone()) {
            Ok(sink) => sink,
            Err(e) => {
                log::error!("Failed to assign subscription ID: {:?}", e);
                return;
            }
        };

        let slots_updates_active = Arc::clone(&self.slots_updates_subscription_map);
        let meta = meta.clone();

        let svm_locker = match meta.get_svm_locker() {
            Ok(locker) => locker,
            Err(e) => {
                log::error!("Failed to get SVM locker for slots updates subscription: {e}");
                if let Err(e) = sink.notify(Err(e.into())) {
                    log::error!(
                        "Failed to send error notification to client for SVM locker failure: {e}"
                    );
                }
                return;
            }
        };

        self.tokio_handle.spawn(async move {
            if let Ok(mut guard) = slots_updates_active.write() {
                guard.insert(sub_id.clone(), sink);
            } else {
                log::error!("Failed to acquire write lock on slots_updates_subscription_map");
                return;
            }

            let rx = svm_locker.subscribe_for_slots_updates();
            let wake = svm_locker.subscription_wake();

            loop {
                // if the subscription has been removed, break the loop
                if let Ok(guard) = slots_updates_active.read() {
                    if guard.get(&sub_id).is_none() {
                        break;
                    }
                } else {
                    log::error!("Failed to acquire read lock on slots_updates_subscription_map");
                    break;
                }

                let Ok(slot_update) = recv_within(&rx, &wake, SUBSCRIPTION_RECHECK).await else {
                    continue;
                };

                let Ok(guard) = slots_updates_active.read() else {
                    log::error!("Failed to acquire read lock on slots_updates_subscription_map");
                    break;
                };

                let Some(sink) = guard.get(&sub_id) else {
                    // The subscription was removed by `slots_updates_unsubscribe`
                    // between the loop-top check and re-acquiring the read lock
                    // here. This is the normal clean-exit path, not an error.
                    break;
                };

                if let Err(e) = sink.notify(Ok(slot_update)) {
                    log::error!("Failed to notify client about slots update event: {e}");
                    break;
                }
            }
        });
    }

    fn slots_updates_unsubscribe(
        &self,
        _meta: Option<Self::Metadata>,
        subscription: SubscriptionId,
    ) -> Result<bool> {
        Self::unsubscribe(
            &self.slots_updates_subscription_map,
            "slots_updates_subscription_map",
            subscription,
        )
    }

    fn block_subscribe(
        &self,
        meta: Self::Metadata,
        subscriber: Subscriber<RpcResponse<RpcBlockUpdate>>,
        filter: RpcBlockSubscribeFilter,
        config: Option<RpcBlockSubscribeConfig>,
    ) {
        // As Agave's pubsub: base64 and no rewards unless asked, and no commitment below
        // `confirmed`.
        let config = config.unwrap_or_default();
        let commitment = config.commitment.unwrap_or_default();
        if !commitment.is_at_least_confirmed() {
            let _ = subscriber.reject(Error::invalid_params(
                "Method does not support commitment below `confirmed`",
            ));
            return;
        }
        let mentions = match filter {
            RpcBlockSubscribeFilter::All => None,
            RpcBlockSubscribeFilter::MentionsAccountOrProgram(key) => match key.parse() {
                Ok(pubkey) => Some(pubkey),
                Err(_) => {
                    let _ = subscriber.reject(Error::invalid_params(
                        "Invalid Request: Invalid mentions_account_or_program provided",
                    ));
                    return;
                }
            },
        };
        let svm_locker = match meta.get_svm_locker() {
            Ok(locker) => locker,
            Err(e) => {
                let _ = subscriber.reject(e.into());
                return;
            }
        };

        let id = self.uid.fetch_add(1, atomic::Ordering::SeqCst);
        let sub_id = SubscriptionId::Number(id as u64);
        let Ok(sink) = subscriber.assign_id(sub_id.clone()) else {
            log::error!("Failed to assign subscription ID");
            return;
        };
        let Ok(mut guard) = self.block_subscription_map.write() else {
            log::error!("Failed to acquire write lock on block_subscription_map");
            return;
        };
        guard.insert(sub_id.clone(), sink);
        drop(guard);

        let rx = svm_locker.subscribe_for_block_updates(
            commitment.commitment,
            mentions,
            RpcBlockConfig {
                encoding: Some(config.encoding.unwrap_or(UiTransactionEncoding::Base64)),
                transaction_details: config.transaction_details,
                rewards: Some(config.show_rewards.unwrap_or_default()),
                commitment: Some(commitment),
                max_supported_transaction_version: config.max_supported_transaction_version,
            },
        );
        let wake = svm_locker.subscription_wake();
        let active = Arc::clone(&self.block_subscription_map);
        self.tokio_handle.spawn(async move {
            loop {
                let Ok(update) = recv_within(&rx, &wake, SUBSCRIPTION_RECHECK).await else {
                    if !active.read().is_ok_and(|guard| guard.contains_key(&sub_id)) {
                        break;
                    }
                    continue;
                };
                let Ok(guard) = active.read() else {
                    break;
                };
                let Some(sink) = guard.get(&sub_id) else {
                    break;
                };
                if let Err(e) = sink.notify(Ok(notification(update.slot, update))) {
                    log::error!("Failed to notify client about block update: {e}");
                    break;
                }
            }
        });
    }

    fn block_unsubscribe(
        &self,
        _meta: Option<Self::Metadata>,
        subscription: SubscriptionId,
    ) -> Result<bool> {
        Self::unsubscribe(
            &self.block_subscription_map,
            "block_subscription_map",
            subscription,
        )
    }

    fn vote_subscribe(&self, meta: Self::Metadata, _subscriber: Subscriber<RpcResponse<()>>) {
        let _ = meta
            .as_ref()
            .map(|m| m.log_warn("Websocket method 'vote_subscribe' is uninmplemented"));
    }

    fn vote_unsubscribe(
        &self,
        _meta: Option<Self::Metadata>,
        _subscription: SubscriptionId,
    ) -> Result<bool> {
        // voteSubscribe is unimplemented, so no vote subscription id can exist.
        Err(Self::invalid_subscription_id_error())
    }

    fn snapshot_subscribe(
        &self,
        meta: Self::Metadata,
        subscriber: Subscriber<crate::surfnet::SnapshotImportNotification>,
        snapshot_url: String,
    ) {
        let _ = meta
            .as_ref()
            .map(|m| m.log_debug("Websocket 'snapshot_subscribe' connection established"));

        // Validate snapshot URL format
        if snapshot_url.is_empty() {
            let error = Error {
                code: ErrorCode::InvalidParams,
                message: "Invalid snapshot URL: URL cannot be empty.".into(),
                data: None,
            };
            if let Err(e) = subscriber.reject(error.clone()) {
                log::error!("Failed to reject subscriber: {:?}", e);
            }
            return;
        }

        let id = self.uid.fetch_add(1, atomic::Ordering::SeqCst);
        let sub_id = SubscriptionId::Number(id as u64);
        let sink = match subscriber.assign_id(sub_id.clone()) {
            Ok(sink) => sink,
            Err(e) => {
                log::error!("Failed to assign subscription ID: {:?}", e);
                return;
            }
        };

        let snapshot_active = Arc::clone(&self.snapshot_subscription_map);
        let meta = meta.clone();

        let svm_locker = match meta.get_svm_locker() {
            Ok(locker) => locker,
            Err(e) => {
                log::error!("Failed to get SVM locker for snapshot subscription: {e}");
                if let Err(e) = sink.notify(Err(e.into())) {
                    log::error!(
                        "Failed to send error notification to client for SVM locker failure: {e}"
                    );
                }
                return;
            }
        };

        self.tokio_handle.spawn(async move {
            if let Ok(mut guard) = snapshot_active.write() {
                guard.insert(sub_id.clone(), sink);
            } else {
                log::error!("Failed to acquire write lock on snapshot_subscription_map");
                return;
            }

            // Generate a unique snapshot ID for this import operation
            let snapshot_id = format!(
                "snapshot_{}",
                chrono::Utc::now().timestamp_nanos_opt().unwrap_or(0)
            );

            // Subscribe to snapshot import updates
            // The locker will send the Started notification through the channel
            let rx = svm_locker.subscribe_for_snapshot_import_updates(&snapshot_url, &snapshot_id);
            let wake = svm_locker.subscription_wake();

            loop {
                // if the subscription has been removed, break the loop
                if let Ok(guard) = snapshot_active.read() {
                    if guard.get(&sub_id).is_none() {
                        break;
                    }
                } else {
                    log::error!("Failed to acquire read lock on snapshot_subscription_map");
                    break;
                }

                let Ok(notification) = recv_within(&rx, &wake, Duration::from_millis(100)).await
                else {
                    continue;
                };

                let Ok(guard) = snapshot_active.read() else {
                    log::error!("Failed to acquire read lock on snapshot_subscription_map");
                    break;
                };

                let Some(sink) = guard.get(&sub_id) else {
                    log::error!("Failed to get sink for subscription ID");
                    break;
                };

                if let Err(e) = sink.notify(Ok(notification)) {
                    log::error!("Failed to notify client about snapshot import update: {e}");
                    break;
                }

                // If the import is completed or failed, we can end the subscription
                if let Ok(guard) = snapshot_active.read() {
                    if let Some(_sink) = guard.get(&sub_id) {
                        // Check if this was the final notification
                        // We'll determine this by checking the status in the last notification
                        // For now, we'll keep the subscription alive in case of multiple imports
                    }
                }
            }
        });
    }

    fn snapshot_unsubscribe(
        &self,
        _meta: Option<Self::Metadata>,
        subscription: SubscriptionId,
    ) -> Result<bool> {
        Self::unsubscribe(
            &self.snapshot_subscription_map,
            "snapshot_subscription_map",
            subscription,
        )
    }
}

#[cfg(test)]
mod tests {
    use solana_client::rpc_filter::{Memcmp, MemcmpEncodedBytes};

    use super::*;

    /// Agave stamps each account notification with the slot of the bank that produced it.
    #[tokio::test(flavor = "multi_thread")]
    async fn account_notifications_carry_the_slot_of_their_update() {
        use jsonrpc_core::futures::StreamExt;
        use solana_commitment_config::CommitmentConfig;

        let setup = crate::tests::helpers::TestSetup::new(crate::rpc::minimal::SurfpoolMinimalRpc);
        let locker = setup.context.svm_locker.clone();
        let rpc = SurfpoolWsRpc {
            uid: atomic::AtomicUsize::new(0),
            signature_subscription_map: Default::default(),
            account_subscription_map: Default::default(),
            program_subscription_map: Default::default(),
            slot_subscription_map: Default::default(),
            slots_updates_subscription_map: Default::default(),
            logs_subscription_map: Default::default(),
            block_subscription_map: Default::default(),
            snapshot_subscription_map: Default::default(),
            tokio_handle: tokio::runtime::Handle::current(),
        };
        let pubkey = Pubkey::new_unique();
        let (subscriber, _id_rx, mut notifications) = Subscriber::new_test("accountSubscribe");
        rpc.account_subscribe(
            Some(SurfpoolWebsocketMeta::new(setup.context.clone(), None)),
            subscriber,
            pubkey.to_string(),
            Some(RpcAccountSubscribeConfig {
                commitment: Some(CommitmentConfig::processed()),
                encoding: None,
            }),
        );
        tokio::time::sleep(tokio::time::Duration::from_millis(200)).await;

        for _ in 0..3 {
            locker.confirm_current_block(&None).await.unwrap();
        }
        let update_slot = locker.get_latest_absolute_slot();
        locker
            .with_svm_writer(|svm| {
                svm.set_account(
                    &pubkey,
                    solana_account::Account {
                        lamports: 1,
                        ..Default::default()
                    },
                )
            })
            .unwrap();

        let notification =
            tokio::time::timeout(tokio::time::Duration::from_secs(5), notifications.next())
                .await
                .unwrap()
                .unwrap();
        let notification: serde_json::Value = serde_json::from_str(&notification).unwrap();
        assert_eq!(
            notification["params"]["result"]["context"]["slot"],
            update_slot
        );
    }

    /// The task wakes on each update instead of on its next poll, and exits on unsubscribe.
    #[tokio::test(flavor = "multi_thread")]
    async fn account_subscription_wakes_on_update_and_ends_on_unsubscribe() {
        use jsonrpc_core::futures::StreamExt;
        use solana_commitment_config::CommitmentConfig;

        let setup = crate::tests::helpers::TestSetup::new(crate::rpc::minimal::SurfpoolMinimalRpc);
        let locker = setup.context.svm_locker.clone();
        // A runtime of its own, so its only task is the subscription's.
        let subscription_runtime = tokio::runtime::Runtime::new().unwrap();
        let rpc = SurfpoolWsRpc {
            uid: atomic::AtomicUsize::new(0),
            signature_subscription_map: Default::default(),
            account_subscription_map: Default::default(),
            program_subscription_map: Default::default(),
            slot_subscription_map: Default::default(),
            slots_updates_subscription_map: Default::default(),
            logs_subscription_map: Default::default(),
            block_subscription_map: Default::default(),
            snapshot_subscription_map: Default::default(),
            tokio_handle: subscription_runtime.handle().clone(),
        };
        let pubkey = Pubkey::new_unique();
        let (subscriber, id_rx, mut notifications) = Subscriber::new_test("accountSubscribe");
        rpc.account_subscribe(
            Some(SurfpoolWebsocketMeta::new(setup.context.clone(), None)),
            subscriber,
            pubkey.to_string(),
            Some(RpcAccountSubscribeConfig {
                commitment: Some(CommitmentConfig::processed()),
                encoding: None,
            }),
        );
        let sub_id = id_rx.await.unwrap().unwrap();
        let subscribed =
            || locker.with_svm_reader(|svm| svm.account_subscriptions.contains_key(&pubkey));
        while !subscribed() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        let set_lamports = |lamports| {
            locker
                .with_svm_writer(|svm| {
                    svm.set_account(
                        &pubkey,
                        solana_account::Account {
                            lamports,
                            ..Default::default()
                        },
                    )
                })
                .unwrap()
        };

        // Each update follows the previous notification, which is when a polling task sleeps.
        let mut fastest = Duration::MAX;
        for lamports in 1..=4 {
            let sent = std::time::Instant::now();
            set_lamports(lamports);
            tokio::time::timeout(Duration::from_secs(5), notifications.next())
                .await
                .unwrap()
                .unwrap();
            if lamports > 1 {
                fastest = fastest.min(sent.elapsed());
            }
        }
        assert!(fastest < Duration::from_millis(25), "{fastest:?}");

        rpc.account_unsubscribe(None, sub_id).unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while subscription_runtime.metrics().num_alive_tasks() > 0 {
            assert!(std::time::Instant::now() < deadline, "task still running");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        subscription_runtime.shutdown_background();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_program_subscribe_rejects_invalid_filters() {
        let rpc = SurfpoolWsRpc {
            uid: atomic::AtomicUsize::new(0),
            signature_subscription_map: Default::default(),
            account_subscription_map: Default::default(),
            program_subscription_map: Default::default(),
            slot_subscription_map: Default::default(),
            slots_updates_subscription_map: Default::default(),
            logs_subscription_map: Default::default(),
            block_subscription_map: Default::default(),
            snapshot_subscription_map: Default::default(),
            tokio_handle: tokio::runtime::Handle::current(),
        };

        for filters in [
            vec![RpcFilterType::DataSize(3); 5],
            vec![RpcFilterType::Memcmp(Memcmp::new(
                0,
                MemcmpEncodedBytes::Base58("0OIl".to_string()),
            ))],
        ] {
            let (subscriber, id_rx, _) = Subscriber::new_test("programSubscribe");
            rpc.program_subscribe(
                None,
                subscriber,
                Pubkey::new_unique().to_string(),
                Some(RpcProgramSubscribeConfig {
                    filters: Some(filters.clone()),
                    ..Default::default()
                }),
            );
            let err = id_rx
                .await
                .unwrap()
                .expect_err(&format!("filters {filters:?} should be rejected"));
            assert_eq!(err.code, ErrorCode::InvalidParams);
        }
    }

    fn test_ws_rpc() -> SurfpoolWsRpc {
        SurfpoolWsRpc {
            uid: atomic::AtomicUsize::new(0),
            signature_subscription_map: Default::default(),
            account_subscription_map: Default::default(),
            program_subscription_map: Default::default(),
            slot_subscription_map: Default::default(),
            slots_updates_subscription_map: Default::default(),
            logs_subscription_map: Default::default(),
            block_subscription_map: Default::default(),
            snapshot_subscription_map: Default::default(),
            tokio_handle: tokio::runtime::Handle::current(),
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn unsubscribe_of_unknown_subscription_matches_agave() {
        let rpc = test_ws_rpc();
        let unknown = SubscriptionId::Number(404);
        for (name, result) in [
            (
                "signature",
                rpc.signature_unsubscribe(None, unknown.clone()),
            ),
            ("account", rpc.account_unsubscribe(None, unknown.clone())),
            ("slot", rpc.slot_unsubscribe(None, unknown.clone())),
            ("logs", rpc.logs_unsubscribe(None, unknown.clone())),
            ("root", rpc.root_unsubscribe(None, unknown.clone())),
            ("program", rpc.program_unsubscribe(None, unknown.clone())),
            (
                "slotsUpdates",
                rpc.slots_updates_unsubscribe(None, unknown.clone()),
            ),
            ("block", rpc.block_unsubscribe(None, unknown.clone())),
            ("vote", rpc.vote_unsubscribe(None, unknown.clone())),
            ("snapshot", rpc.snapshot_unsubscribe(None, unknown.clone())),
        ] {
            let err = result.expect_err(&format!("{name} unsubscribe should reject an unknown id"));
            assert_eq!(err.code, ErrorCode::InvalidParams, "{name}");
            assert_eq!(err.message, "Invalid subscription id.", "{name}");
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn logs_unsubscribe_releases_the_svm_sender() {
        let setup = crate::tests::helpers::TestSetup::new(crate::rpc::minimal::SurfpoolMinimalRpc);
        let locker = setup.context.svm_locker.clone();
        let rpc = test_ws_rpc();
        let (subscriber, id_rx, _notifications) = Subscriber::new_test("logsSubscribe");
        rpc.logs_subscribe(
            Some(SurfpoolWebsocketMeta::new(setup.context.clone(), None)),
            subscriber,
            None,
            None,
        );
        let id = id_rx.await.unwrap().unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while locker.with_svm_reader(|svm| svm.logs_subscriptions.is_empty()) {
            assert!(
                std::time::Instant::now() < deadline,
                "subscription was never registered"
            );
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        rpc.logs_unsubscribe(None, id).unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        assert_eq!(
            locker.with_svm_reader(|svm| svm.logs_subscriptions.len()),
            0,
            "an unsubscribed logs subscription is never pruned from the SVM"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn account_subscribe_honours_finalized_commitment() {
        use crossbeam_channel::unbounded;
        use jsonrpc_core::futures::StreamExt;
        use solana_commitment_config::CommitmentConfig;
        use solana_signer::Signer;
        use solana_system_interface::instruction as system_instruction;
        use solana_transaction::{Transaction, versioned::VersionedTransaction};

        let setup = crate::tests::helpers::TestSetup::new(crate::rpc::minimal::SurfpoolMinimalRpc);
        let locker = setup.context.svm_locker.clone();
        let rpc = test_ws_rpc();
        let payer = solana_keypair::Keypair::new();
        locker
            .airdrop(&payer.pubkey(), 2_000_000_000)
            .unwrap()
            .unwrap();
        let recipient = Pubkey::new_unique();
        let (subscriber, _id_rx, mut notifications) = Subscriber::new_test("accountSubscribe");
        rpc.account_subscribe(
            Some(SurfpoolWebsocketMeta::new(setup.context.clone(), None)),
            subscriber,
            payer.pubkey().to_string(),
            Some(RpcAccountSubscribeConfig {
                commitment: Some(CommitmentConfig::finalized()),
                encoding: None,
            }),
        );
        tokio::time::sleep(tokio::time::Duration::from_millis(200)).await;
        let finalized_slot =
            locker.with_svm_reader(|svm| svm.slot_for_commitment(&CommitmentConfig::finalized()));
        let recent_blockhash = locker.with_svm_reader(|svm| svm.latest_blockhash());
        let tx = Transaction::new_signed_with_payer(
            &[system_instruction::transfer(
                &payer.pubkey(),
                &recipient,
                1_000_000,
            )],
            Some(&payer.pubkey()),
            &[&payer],
            recent_blockhash,
        );
        let (status_tx, _status_rx) = unbounded();
        locker
            .process_transaction(
                &None,
                VersionedTransaction::from(tx),
                status_tx,
                false,
                true,
            )
            .await
            .unwrap();
        let update_slot = locker.get_latest_absolute_slot();
        assert!(update_slot > finalized_slot);
        let early = tokio::time::timeout(
            tokio::time::Duration::from_millis(300),
            notifications.next(),
        )
        .await;
        assert!(
            early.is_err(),
            "finalized accountSubscribe delivered an update for slot {update_slot} while finalized is {finalized_slot}"
        );

        // The held update goes out once its slot finalizes.
        let mut confirmed = 0;
        while locker.with_svm_reader(|svm| svm.slot_for_commitment(&CommitmentConfig::finalized()))
            < update_slot
        {
            locker.confirm_current_block(&None).await.unwrap();
            confirmed += 1;
            assert!(confirmed <= 64, "update slot never finalized");
        }
        let notification =
            tokio::time::timeout(tokio::time::Duration::from_secs(5), notifications.next())
                .await
                .expect("finalized accountSubscribe should deliver after the slot finalizes")
                .unwrap();
        let notification: serde_json::Value = serde_json::from_str(&notification).unwrap();
        assert_eq!(
            notification["params"]["result"]["context"]["slot"],
            update_slot
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn program_subscribe_honours_finalized_commitment() {
        use jsonrpc_core::futures::StreamExt;
        use solana_commitment_config::CommitmentConfig;

        let setup = crate::tests::helpers::TestSetup::new(crate::rpc::minimal::SurfpoolMinimalRpc);
        let locker = setup.context.svm_locker.clone();
        let rpc = test_ws_rpc();
        let program_id = Pubkey::new_unique();
        let account_pubkey = Pubkey::new_unique();
        let (subscriber, _id_rx, mut notifications) = Subscriber::new_test("programSubscribe");
        rpc.program_subscribe(
            Some(SurfpoolWebsocketMeta::new(setup.context.clone(), None)),
            subscriber,
            program_id.to_string(),
            Some(RpcProgramSubscribeConfig {
                commitment: Some(CommitmentConfig::finalized()),
                encoding: None,
                filters: None,
            }),
        );
        tokio::time::sleep(tokio::time::Duration::from_millis(200)).await;
        let finalized_slot =
            locker.with_svm_reader(|svm| svm.slot_for_commitment(&CommitmentConfig::finalized()));
        locker
            .with_svm_writer(|svm| {
                svm.set_account(
                    &account_pubkey,
                    solana_account::Account {
                        lamports: 1_000_000,
                        owner: program_id,
                        ..Default::default()
                    },
                )
            })
            .unwrap();
        let update_slot = locker.get_latest_absolute_slot();
        assert!(update_slot > finalized_slot);
        let early = tokio::time::timeout(
            tokio::time::Duration::from_millis(300),
            notifications.next(),
        )
        .await;
        assert!(
            early.is_err(),
            "finalized programSubscribe delivered an update for slot {update_slot} while finalized is {finalized_slot}"
        );
        let mut confirmed = 0;
        while locker.with_svm_reader(|svm| svm.slot_for_commitment(&CommitmentConfig::finalized()))
            < update_slot
        {
            locker.confirm_current_block(&None).await.unwrap();
            confirmed += 1;
            assert!(confirmed <= 64, "update slot never finalized");
        }
        let notification =
            tokio::time::timeout(tokio::time::Duration::from_secs(5), notifications.next())
                .await
                .expect("finalized programSubscribe should deliver after the slot finalizes")
                .unwrap();
        let notification: serde_json::Value = serde_json::from_str(&notification).unwrap();
        assert_eq!(
            notification["params"]["result"]["context"]["slot"],
            update_slot
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn program_subscribe_queues_updates_below_commitment() {
        use jsonrpc_core::futures::StreamExt;
        use solana_commitment_config::CommitmentConfig;

        let setup = crate::tests::helpers::TestSetup::new(crate::rpc::minimal::SurfpoolMinimalRpc);
        let locker = setup.context.svm_locker.clone();
        let rpc = test_ws_rpc();
        let program_id = Pubkey::new_unique();
        let (subscriber, _id_rx, mut notifications) = Subscriber::new_test("programSubscribe");
        rpc.program_subscribe(
            Some(SurfpoolWebsocketMeta::new(setup.context.clone(), None)),
            subscriber,
            program_id.to_string(),
            Some(RpcProgramSubscribeConfig {
                commitment: Some(CommitmentConfig::finalized()),
                encoding: None,
                filters: None,
            }),
        );
        tokio::time::sleep(tokio::time::Duration::from_millis(200)).await;
        let finalized_slot =
            locker.with_svm_reader(|svm| svm.slot_for_commitment(&CommitmentConfig::finalized()));
        for lamports in [1_000_000u64, 2_000_000u64] {
            let account_pubkey = Pubkey::new_unique();
            locker
                .with_svm_writer(|svm| {
                    svm.set_account(
                        &account_pubkey,
                        solana_account::Account {
                            lamports,
                            owner: program_id,
                            ..Default::default()
                        },
                    )
                })
                .unwrap();
        }
        let update_slot = locker.get_latest_absolute_slot();
        assert!(update_slot > finalized_slot);
        let early = tokio::time::timeout(
            tokio::time::Duration::from_millis(300),
            notifications.next(),
        )
        .await;
        assert!(
            early.is_err(),
            "finalized programSubscribe delivered an update before the slot finalized"
        );

        let mut confirmed = 0;
        while locker.with_svm_reader(|svm| svm.slot_for_commitment(&CommitmentConfig::finalized()))
            < update_slot
        {
            locker.confirm_current_block(&None).await.unwrap();
            confirmed += 1;
            assert!(confirmed <= 64, "update slot never finalized");
        }

        for expected_lamports in [1_000_000u64, 2_000_000u64] {
            let notification =
                tokio::time::timeout(tokio::time::Duration::from_secs(5), notifications.next())
                    .await
                    .expect("queued programSubscribe update should deliver after finalization")
                    .unwrap();
            let notification: serde_json::Value = serde_json::from_str(&notification).unwrap();
            assert_eq!(
                notification["params"]["result"]["value"]["account"]["lamports"],
                expected_lamports
            );
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn account_subscribe_clears_waiting_updates_on_reset() {
        use jsonrpc_core::futures::StreamExt;
        use solana_commitment_config::CommitmentConfig;

        let setup = crate::tests::helpers::TestSetup::new(crate::rpc::minimal::SurfpoolMinimalRpc);
        let locker = setup.context.svm_locker.clone();
        let rpc = test_ws_rpc();
        let account_pubkey = Pubkey::new_unique();
        let (subscriber, _id_rx, mut notifications) = Subscriber::new_test("accountSubscribe");
        rpc.account_subscribe(
            Some(SurfpoolWebsocketMeta::new(setup.context.clone(), None)),
            subscriber,
            account_pubkey.to_string(),
            Some(RpcAccountSubscribeConfig {
                commitment: Some(CommitmentConfig::finalized()),
                encoding: None,
            }),
        );
        tokio::time::sleep(tokio::time::Duration::from_millis(200)).await;
        let finalized_slot =
            locker.with_svm_reader(|svm| svm.slot_for_commitment(&CommitmentConfig::finalized()));
        locker
            .with_svm_writer(|svm| {
                svm.set_account(
                    &account_pubkey,
                    solana_account::Account {
                        lamports: 1_000_000,
                        ..Default::default()
                    },
                )
            })
            .unwrap();
        let stale_slot = locker.get_latest_absolute_slot();
        assert!(stale_slot > finalized_slot);
        tokio::time::sleep(tokio::time::Duration::from_millis(150)).await;

        locker.reset_network(&None).await.unwrap();
        tokio::time::sleep(tokio::time::Duration::from_millis(150)).await;

        locker
            .with_svm_writer(|svm| {
                svm.set_account(
                    &account_pubkey,
                    solana_account::Account {
                        lamports: 2_000_000,
                        ..Default::default()
                    },
                )
            })
            .unwrap();
        let fresh_slot = locker.get_latest_absolute_slot();
        assert!(fresh_slot < stale_slot);

        let mut confirmed = 0;
        while locker.with_svm_reader(|svm| svm.slot_for_commitment(&CommitmentConfig::finalized()))
            < fresh_slot
        {
            locker.confirm_current_block(&None).await.unwrap();
            confirmed += 1;
            assert!(confirmed <= 64, "fresh update slot never finalized");
        }
        let notification =
            tokio::time::timeout(tokio::time::Duration::from_secs(5), notifications.next())
                .await
                .expect("fresh update should deliver after a network reset")
                .unwrap();
        let notification: serde_json::Value = serde_json::from_str(&notification).unwrap();
        assert_eq!(
            notification["params"]["result"]["context"]["slot"],
            fresh_slot
        );
        assert_eq!(
            notification["params"]["result"]["value"]["lamports"],
            2_000_000
        );
    }
}
