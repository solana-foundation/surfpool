use std::{
    collections::{BTreeMap, HashMap, HashSet},
    str::FromStr,
};

use agave_feature_set::{FeatureSet, upgrade_bpf_stake_program_to_v5};
use itertools::Itertools;
use jsonrpc_core::{BoxFuture, Error, Result};
use jsonrpc_derive::rpc;
use litesvm::types::{FailedTransactionMetadata, SimulatedTransactionInfo, TransactionMetadata};
use solana_account::ReadableAccount;
use solana_account_decoder::{
    UiAccount, parse_account_data::SplTokenAdditionalDataV2,
    parse_token::token_amount_to_ui_amount_v3,
};
use solana_client::{
    rpc_config::{
        RpcAccountInfoConfig, RpcBlockConfig, RpcBlocksConfigWrapper, RpcContextConfig,
        RpcEncodingConfigWrapper, RpcEpochConfig, RpcRequestAirdropConfig,
        RpcSendTransactionConfig, RpcSignatureStatusConfig, RpcSignaturesForAddressConfig,
        RpcSimulateTransactionConfig, RpcTransactionConfig,
    },
    rpc_custom_error::RpcCustomError,
    rpc_response::{
        RpcBlockhash, RpcConfirmedTransactionStatusWithSignature, RpcContactInfo,
        RpcInflationReward, RpcPerfSample, RpcPrioritizationFee, RpcSimulateTransactionResult,
    },
};
use solana_clock::{Slot, UnixTimestamp};
use solana_commitment_config::{CommitmentConfig, CommitmentLevel};
use solana_compute_budget_interface::ComputeBudgetInstruction;
use solana_message::{AccountKeys, VersionedMessage, compiled_instruction::CompiledInstruction};
use solana_program_pack::Pack;
use solana_pubkey::Pubkey;
use solana_rpc_client_api::response::Response as RpcResponse;
use solana_sdk_ids::compute_budget;
use solana_signature::Signature;
use solana_transaction::versioned::VersionedTransaction;
use solana_transaction_error::TransactionError;
use solana_transaction_status::{
    EncodedConfirmedTransactionWithStatusMeta, EncodedTransactionWithStatusMeta,
    TransactionBinaryEncoding, TransactionConfirmationStatus, TransactionStatus,
    TransactionTokenBalance, UiConfirmedBlock, UiLoadedAddresses, UiTransactionEncoding,
    UiTransactionTokenBalance, map_inner_instructions, parse_ui_inner_instructions,
};
use spl_token_2022_interface::extension::StateWithExtensions;
use surfpool_types::{
    SerialVmMutationResult, SerialVmMutationTask, SimnetCommand, TransactionStatusEvent,
};

use super::{
    RunloopContext, State, SurfnetRpcContext,
    utils::{
        MAX_GET_INFLATION_REWARD_ADDRESSES, MAX_GET_SIGNATURE_STATUSES_QUERY_ITEMS,
        MAX_PRIORITIZATION_FEE_ACCOUNTS, decode_and_deserialize, decode_rpc_versioned_transaction,
        into_versioned_transaction, verify_and_parse_signatures_for_address_params,
        verify_input_count, verify_pubkey, verify_pubkeys,
    },
};
use crate::{
    SURFPOOL_IDENTITY_PUBKEY,
    error::{SurfpoolError, SurfpoolResult},
    rpc::utils::{adjust_default_transaction_config, get_default_transaction_config},
    surfnet::{GetTransactionResult, svm::SurfnetSvm},
    types::{SurfnetTransactionStatus, surfpool_tx_metadata_to_litesvm_tx_metadata},
};

const MAX_PRIORITIZATION_FEE_BLOCKS_CACHE: usize = 150;

#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SurfpoolRpcSendTransactionConfig {
    #[serde(flatten)]
    pub base: RpcSendTransactionConfig,
    /// skip sign verification for this txn (overrides global config)
    pub skip_sig_verify: Option<bool>,
}

/// Comparison bounds for a numeric field
#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
pub struct ComparisonFilter<T> {
    pub gte: Option<T>,
    pub gt: Option<T>,
    pub lte: Option<T>,
    pub lt: Option<T>,
}

/// Sort order for RPC responses
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum SortOrder {
    #[default]
    Desc,
    Asc,
}

/// Detail level for `getTransactionsForAddress` results.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum TransactionsForAddressDetails {
    /// Only return signatures
    #[default]
    Signatures,
    /// Full transactions and metadata.
    Full,
}

/// Transaction success filter for `getTransactionsForAddress`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum TransactionsForAddressStatusFilter {
    #[default]
    Any,
    Succeeded,
    Failed,
}

/// Token-account activity filter for `getTransactionsForAddress`
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum TransactionsForAddressTokenFilter {
    /// Only transactions where the address appears directly (default).
    #[default]
    None,
    /// Also include transactions touching a token account owned by the address.
    All,
    /// Like `all`, but only when the owned token account's balance changed.
    BalanceChanged,
}

/// Server-side filters accepted by `getTransactionsForAddress`.
#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RpcTransactionsForAddressFilters {
    pub slot: Option<ComparisonFilter<u64>>,
    pub block_time: Option<ComparisonFilter<i64>>,
    pub status: Option<TransactionsForAddressStatusFilter>,
    pub token_accounts: Option<TransactionsForAddressTokenFilter>,
}

/// Configuration for the `getTransactionsForAddress` RPC method.
///
/// Mirrors the Superbank `getTransactionsForAddress` options.
#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RpcGetTransactionsForAddressConfig {
    pub transaction_details: Option<TransactionsForAddressDetails>,
    pub sort_order: Option<SortOrder>,
    /// Max results. Defaults/caps to 1000 for `signatures`, 100 for `full`.
    pub limit: Option<usize>,
    /// Cursor from a previous response's `paginationToken`, results returned
    /// after this signature.
    pub pagination_token: Option<String>,
    /// Accepted for compatibility, the local ledger treats stored transactions
    /// as finalized.
    #[serde(flatten)]
    pub commitment: Option<CommitmentConfig>,
    /// Encoding for `full` transaction details (default `json`).
    pub encoding: Option<UiTransactionEncoding>,
    pub max_supported_transaction_version: Option<u8>,
    pub filters: Option<RpcTransactionsForAddressFilters>,
}

/// A single `signatures` entry in a `getTransactionsForAddress` response.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RpcTransactionForAddressSignatureInfo {
    pub signature: String,
    pub slot: Slot,
    pub transaction_index: Option<usize>,
    pub err: Option<TransactionError>,
    pub memo: Option<String>,
    pub block_time: Option<i64>,
    pub confirmation_status: Option<TransactionConfirmationStatus>,
}

/// A single `full` entry in a `getTransactionsForAddress` response.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RpcTransactionForAddressFullInfo {
    pub slot: Slot,
    pub transaction_index: Option<usize>,
    pub block_time: Option<i64>,
    #[serde(flatten)]
    pub transaction: EncodedTransactionWithStatusMeta,
}

/// One entry of a `getTransactionsForAddress` response — either signature
/// metadata or a full transaction, depending on `transactionDetails`.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(untagged)]
pub enum RpcTransactionForAddressEntry {
    Signature(RpcTransactionForAddressSignatureInfo),
    Full(Box<RpcTransactionForAddressFullInfo>),
}

/// Response envelope for `getTransactionsForAddress`.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RpcTransactionsForAddressResult {
    pub data: Vec<RpcTransactionForAddressEntry>,
    pub pagination_token: Option<String>,
}

#[rpc]
pub trait Full {
    type Metadata;

    /// Retrieves inflation rewards for a list of addresses over a specified epoch or context.
    ///
    /// This RPC method allows you to query the inflation rewards credited to specific validator or voter addresses
    /// in a given epoch or range of slots. The rewards are provided as lamports, which are the smallest unit of SOL.
    ///
    /// ## Parameters
    /// - `address_strs`: A list of base-58 encoded public keys for which to query inflation rewards.
    /// - `config`: An optional configuration that allows you to specify:
    ///     - `epoch`: The epoch to query for inflation rewards. If `None`, the current epoch is used.
    ///     - `commitment`: The optional commitment level to use when querying for rewards.
    ///     - `min_context_slot`: The minimum slot to be considered when retrieving the rewards.
    ///
    /// ## Returns
    /// - `BoxFuture<Result<Vec<Option<RpcInflationReward>>>>`: A future that resolves to a vector of inflation reward information for each address provided.
    ///
    /// ## Example Request (JSON-RPC)
    /// ```json
    /// {
    ///   "jsonrpc": "2.0",
    ///   "id": 1,
    ///   "method": "getInflationReward",
    ///   "params": [
    ///     ["3HgA9r8H9z5Pb2L6Pt5Yq1QoFwgr6YwdKKUh9n2ANp5U", "BBh1FwXts8EZY6rPZ5kS2ygq99wYjFd5K5daRjc7eF9X"],
    ///     {
    ///       "epoch": 200,
    ///       "commitment": {"commitment": "finalized"}
    ///     }
    ///   ]
    /// }
    /// ```
    ///
    /// ## Example Response
    /// ```json
    /// {
    ///   "jsonrpc": "2.0",
    ///   "result": [
    ///     {
    ///       "epoch": 200,
    ///       "effectiveSlot": 123456,
    ///       "amount": 5000000,
    ///       "postBalance": 1000000000,
    ///       "commission": 10
    ///     },
    ///     null
    ///   ]
    /// }
    /// ```
    ///
    /// # Notes
    /// - The `address_strs` parameter should contain the list of addresses for which to query rewards.
    /// - The response is a vector where each entry corresponds to an address in the `address_strs` input list.
    /// - If an address did not receive any reward during the query period, its corresponding entry in the result will be `null`.
    /// - The `amount` field represents the inflation reward (in lamports) that was credited to the address during the epoch.
    /// - The `post_balance` field represents the account balance after the reward was applied.
    /// - The `commission` field, if present, indicates the percentage commission (as an integer) for a vote account when the reward was credited.
    ///
    /// ## Example Response Interpretation
    /// - In the example response, the first address `3HgA9r8H9z5Pb2L6Pt5Yq1QoFwgr6YwdKKUh9n2ANp5U` received 5,000,000 lamports during epoch 200, with a post-reward balance of 1,000,000,000 lamports and a 10% commission.
    /// - The second address did not receive any inflation reward (represented as `null`).
    #[rpc(meta, name = "getInflationReward")]
    fn get_inflation_reward(
        &self,
        meta: Self::Metadata,
        address_strs: Vec<String>,
        config: Option<RpcEpochConfig>,
    ) -> BoxFuture<Result<Vec<Option<RpcInflationReward>>>>;

    /// Retrieves the list of cluster nodes and their contact information.
    ///
    /// This RPC method returns a list of nodes in the cluster, including their public keys and various
    /// communication ports, such as the gossip, Tpu, and RPC ports. This information is essential for
    /// understanding the connectivity and configuration of nodes in a Solana cluster.
    ///
    /// ## Returns
    /// - `Result<Vec<RpcContactInfo>>`: A result containing a vector of `RpcContactInfo` objects, each representing a node's contact information in the cluster.
    ///
    /// ## Example Request (JSON-RPC)
    /// ```json
    /// {
    ///   "jsonrpc": "2.0",
    ///   "id": 1,
    ///   "method": "getClusterNodes",
    ///   "params": []
    /// }
    /// ```
    ///
    /// ## Example Response
    /// ```json
    /// {
    ///   "jsonrpc": "2.0",
    ///   "result": [
    ///     {
    ///       "pubkey": "3HgA9r8H9z5Pb2L6Pt5Yq1QoFwgr6YwdKKUh9n2ANp5U",
    ///       "gossip": "127.0.0.1:8001",
    ///       "tvu": "127.0.0.1:8002",
    ///       "tpu": "127.0.0.1:8003",
    ///       "tpu_quic": "127.0.0.1:8004",
    ///       "rpc": "127.0.0.1:8899",
    ///       "pubsub": "127.0.0.1:8900",
    ///       "version": "v1.9.0",
    ///       "feature_set": 1,
    ///       "shred_version": 3
    ///     }
    ///   ]
    /// }
    /// ```
    ///
    /// # Notes
    /// - The response contains a list of nodes, each identified by its public key and with multiple optional ports for different services.
    /// - If a port is not configured, its value will be `null`.
    /// - The `version` field contains the software version of the node.
    #[rpc(meta, name = "getClusterNodes")]
    fn get_cluster_nodes(&self, meta: Self::Metadata) -> Result<Vec<RpcContactInfo>>;

    /// Retrieves recent performance samples of the Solana network.
    ///
    /// This RPC method provides performance metrics from the most recent samples, such as the number
    /// of transactions processed, slots, and the period over which these metrics were collected.
    ///
    /// ## Parameters
    /// - `limit`: An optional parameter that specifies the maximum number of performance samples to return. If not provided, all available samples will be returned.
    ///
    /// ## Returns
    /// - `Result<Vec<RpcPerfSample>>`: A result containing a vector of `RpcPerfSample` objects, each representing a snapshot of the network's performance for a particular slot.
    ///
    /// ## Example Request (JSON-RPC)
    /// ```json
    /// {
    ///   "jsonrpc": "2.0",
    ///   "id": 1,
    ///   "method": "getRecentPerformanceSamples",
    ///   "params": [10]
    /// }
    /// ```
    ///
    /// ## Example Response
    /// ```json
    /// {
    ///   "jsonrpc": "2.0",
    ///   "result": [
    ///     {
    ///       "slot": 12345,
    ///       "num_transactions": 1000,
    ///       "num_non_vote_transactions": 800,
    ///       "num_slots": 10,
    ///       "sample_period_secs": 60
    ///     }
    ///   ]
    /// }
    /// ```
    ///
    /// # Notes
    /// - The `num_transactions` field represents the total number of transactions processed in the given slot.
    /// - The `num_non_vote_transactions` field is optional and represents the number of transactions that are not related to voting.
    /// - The `num_slots` field indicates the number of slots sampled for the given period.
    /// - The `sample_period_secs` represents the time period in seconds over which the performance sample was taken.
    #[rpc(meta, name = "getRecentPerformanceSamples")]
    fn get_recent_performance_samples(
        &self,
        meta: Self::Metadata,
        limit: Option<usize>,
    ) -> Result<Vec<RpcPerfSample>>;

    /// Retrieves the status of multiple transactions given their signatures.
    ///
    /// This RPC call returns the status of transactions, including details such as the transaction's
    /// slot, the number of confirmations it has, its success or failure status, and any errors that might have occurred.
    /// Optionally, it can also provide transaction history search results based on the provided configuration.
    ///
    /// ## Parameters
    /// - `signatureStrs`: A list of base-58 encoded transaction signatures for which the statuses are to be retrieved.
    /// - `config`: An optional configuration object to modify the query, such as enabling search for transaction history.
    ///   - If `None`, defaults to querying the current status of the provided transactions.
    ///
    /// ## Returns
    /// A response containing:
    /// - `value`: A list of transaction statuses corresponding to the provided transaction signatures. Each entry in the list can be:
    ///   - A successful status (`status` field set to `"Ok"`)
    ///   - An error status (`status` field set to `"Err"`)
    ///   - A transaction's error information (e.g., `InsufficientFundsForFee`, `AccountNotFound`, etc.)
    ///   - The slot in which the transaction was processed.
    ///   - The number of confirmations the transaction has received (if applicable).
    ///   - The confirmation status (`"processed"`, `"confirmed"`, or `"finalized"`).
    ///
    /// ## Example Request
    /// ```json
    /// {
    ///   "jsonrpc": "2.0",
    ///   "id": 1,
    ///   "method": "getSignatureStatuses",
    ///   "params": [
    ///     [
    ///       "5FJkGv5JrMwWe6Eqn24Lz6vgsJ9y8g4rVZn3z9pKfqGhWR23Zef5GjS6SCN8h4J7rb42yYoA4m83d5V7A2KhQkm3",
    ///       "5eJZXh7FnSeFw5uJ5t9t5bjsKqS7khtjeFu6gAtfhsNj5fQYs5KZ5ZscknzFhfQj2rNJ4W2QqijKsyZk8tqbrT9m"
    ///     ],
    ///     {
    ///       "searchTransactionHistory": true
    ///     }
    ///   ]
    /// }
    /// ```
    ///
    /// ## Example Response
    /// ```json
    /// {
    ///   "jsonrpc": "2.0",
    ///   "id": 1,
    ///   "result": {
    ///     "value": [
    ///       {
    ///         "slot": 1234567,
    ///         "confirmations": 5,
    ///         "status": {
    ///           "ok": {}
    ///         },
    ///         "err": null,
    ///         "confirmationStatus": "confirmed"
    ///       },
    ///       {
    ///         "slot": 1234568,
    ///         "confirmations": 3,
    ///         "status": {
    ///           "err": {
    ///             "insufficientFundsForFee": {}
    ///           }
    ///         },
    ///         "err": {
    ///           "insufficientFundsForFee": {}
    ///         },
    ///         "confirmationStatus": "processed"
    ///       }
    ///     ]
    ///   }
    /// }
    /// ```
    ///
    /// ## Errors
    /// - Returns an error if there was an issue processing the request, such as network failures or invalid signatures.
    ///
    /// # Notes
    /// - The `TransactionStatus` contains various error types (e.g., `TransactionError`) and confirmation statuses (e.g., `TransactionConfirmationStatus`), which can be used to determine the cause of failure or the progress of the transaction's confirmation.
    ///
    /// # See Also
    /// - [`TransactionStatus`](#TransactionStatus)
    /// - [`RpcSignatureStatusConfig`](#RpcSignatureStatusConfig)
    /// - [`TransactionError`](#TransactionError)
    /// - [`TransactionConfirmationStatus`](#TransactionConfirmationStatus)
    #[rpc(meta, name = "getSignatureStatuses")]
    fn get_signature_statuses(
        &self,
        meta: Self::Metadata,
        signature_strs: Vec<String>,
        config: Option<RpcSignatureStatusConfig>,
    ) -> BoxFuture<Result<RpcResponse<Vec<Option<TransactionStatus>>>>>;

    /// Retrieves the maximum slot number for which data may be retransmitted.
    ///
    /// This RPC call returns the highest slot that can be retransmitted in the cluster, typically
    /// representing the latest possible slot that may still be valid for network retransmissions.
    ///
    /// ## Returns
    /// A response containing:
    /// - `value`: The maximum slot number available for retransmission. This is an integer value representing the highest slot
    ///   for which data can be retrieved or retransmitted from the network.
    ///
    /// ## Example Request
    /// ```json
    /// {
    ///   "jsonrpc": "2.0",
    ///   "id": 1,
    ///   "method": "getMaxRetransmitSlot",
    ///   "params": []
    /// }
    /// ```
    ///
    /// ## Example Response
    /// ```json
    /// {
    ///   "jsonrpc": "2.0",
    ///   "id": 1,
    ///   "result": {
    ///     "value": 1234567
    ///   }
    /// }
    /// ```
    ///
    /// ## Errors
    /// - Returns an error if there was an issue processing the request, such as network failure.
    ///
    /// # Notes
    /// - The slot number returned by this RPC call can be used to identify the highest valid slot for retransmission,
    ///   which may be useful for managing data synchronization across nodes in the cluster.
    ///
    /// # See Also
    /// - `getSlot`
    #[rpc(meta, name = "getMaxRetransmitSlot")]
    fn get_max_retransmit_slot(&self, meta: Self::Metadata) -> Result<Slot>;

    /// Retrieves the maximum slot number for which shreds may be inserted into the ledger.
    ///
    /// This RPC call returns the highest slot for which data can still be inserted (shredded) into the ledger,
    /// typically indicating the most recent slot that can be included in the block production process.
    ///
    /// ## Returns
    /// A response containing:
    /// - `value`: The maximum slot number for which shreds can be inserted. This is an integer value that represents
    ///   the latest valid slot for including data in the ledger.
    ///
    /// ## Example Request
    /// ```json
    /// {
    ///   "jsonrpc": "2.0",
    ///   "id": 1,
    ///   "method": "getMaxShredInsertSlot",
    ///   "params": []
    /// }
    /// ```
    ///
    /// ## Example Response
    /// ```json
    /// {
    ///   "jsonrpc": "2.0",
    ///   "id": 1,
    ///   "result": {
    ///     "value": 1234567
    ///   }
    /// }
    /// ```
    ///
    /// ## Errors
    /// - Returns an error if there was an issue processing the request, such as network failure.
    ///
    /// # Notes
    /// - This method is used to identify the highest slot where data can still be added to the ledger.
    ///   This is useful for managing the block insertion process and synchronizing data across the network.
    ///
    /// # See Also
    /// - `getSlot`
    #[rpc(meta, name = "getMaxShredInsertSlot")]
    fn get_max_shred_insert_slot(&self, meta: Self::Metadata) -> Result<Slot>;

    /// Requests an airdrop of lamports to the specified public key.
    ///
    /// This RPC call triggers the network to send a specified amount of lamports to the given public key.
    /// It is commonly used for testing or initial setup of accounts.
    ///
    /// ## Parameters
    /// - `pubkeyStr`: The public key (as a base-58 encoded string) to which the airdrop will be sent.
    /// - `lamports`: The amount of lamports to be sent. This is the smallest unit of the native cryptocurrency.
    /// - `config`: Optional configuration for the airdrop request.
    ///
    /// ## Returns
    /// A response containing:
    /// - `value`: A string representing the transaction signature for the airdrop request. This signature can be
    ///   used to track the status of the transaction.
    ///
    /// ## Example Request
    /// ```json
    /// {
    ///   "jsonrpc": "2.0",
    ///   "id": 1,
    ///   "method": "requestAirdrop",
    ///   "params": [
    ///     "PublicKeyHere",
    ///     1000000,
    ///     {}
    ///   ]
    /// }
    /// ```
    ///
    /// ## Example Response
    /// ```json
    /// {
    ///   "jsonrpc": "2.0",
    ///   "id": 1,
    ///   "result": "TransactionSignatureHere"
    /// }
    /// ```
    ///
    /// ## Errors
    /// - Returns an error if there is an issue with the airdrop request, such as invalid public key or insufficient funds.
    ///
    /// # Notes
    /// - Airdrop requests are commonly used for testing or initializing accounts in the development environment.
    ///   This is not typically used in a production environment where real funds are at stake.
    ///
    /// # See Also
    /// - `getBalance`
    #[rpc(meta, name = "requestAirdrop")]
    fn request_airdrop(
        &self,
        meta: Self::Metadata,
        pubkey_str: String,
        lamports: u64,
        config: Option<RpcRequestAirdropConfig>,
    ) -> Result<String>;

    /// Sends a transaction to the network.
    ///
    /// This RPC method is used to submit a signed transaction to the network for processing.
    /// The transaction will be broadcast to the network, and the method returns a transaction signature
    /// that can be used to track the transaction's status.
    ///
    /// ## Parameters
    /// - `data`: The serialized transaction data in a specified encoding format.
    /// - `config`: Optional configuration for the transaction submission, including settings for retries, commitment level,
    ///   and encoding.
    ///
    /// ## Returns
    /// A response containing:
    /// - `value`: A string representing the transaction signature for the submitted transaction.
    ///
    /// ## Example Request
    /// ```json
    /// {
    ///   "jsonrpc": "2.0",
    ///   "id": 1,
    ///   "method": "sendTransaction",
    ///   "params": [
    ///     "TransactionDataHere",
    ///     {
    ///       "skipPreflight": false,
    ///       "preflightCommitment": "processed",
    ///       "encoding": "base64",
    ///       "maxRetries": 3
    ///     }
    ///   ]
    /// }
    /// ```
    ///
    /// ## Example Response
    /// ```json
    /// {
    ///   "jsonrpc": "2.0",
    ///   "id": 1,
    ///   "result": "TransactionSignatureHere"
    /// }
    /// ```
    ///
    /// ## Errors
    /// - Returns an error if the transaction fails to send, such as network issues or invalid transaction data.
    ///
    /// # Notes
    /// - This method is primarily used for submitting a signed transaction to the network and obtaining a signature
    ///   to track the transaction's status.
    /// - The `skipPreflight` option, if set to true, bypasses the preflight checks to speed up the transaction submission.
    ///
    /// # See Also
    /// - `getTransactionStatus`
    #[rpc(meta, name = "sendTransaction")]
    fn send_transaction(
        &self,
        meta: Self::Metadata,
        data: String,
        config: Option<SurfpoolRpcSendTransactionConfig>,
    ) -> BoxFuture<Result<String>>;

    /// Simulates a transaction without sending it to the network.
    ///
    /// This RPC method simulates a transaction locally, allowing users to check how a transaction would
    /// behave on the blockchain without actually broadcasting it. It is useful for testing and debugging
    /// before sending a transaction to the network.
    ///
    /// ## Parameters
    /// - `data`: The serialized transaction data in a specified encoding format.
    /// - `config`: Optional configuration for simulating the transaction, including settings for signature verification,
    ///   blockhash replacement, and more.
    ///
    /// ## Returns
    /// A response containing:
    /// - `value`: An object with the result of the simulation, which includes information such as errors,
    ///   logs, accounts, units consumed, and return data.
    ///
    /// ## Example Request
    /// ```json
    /// {
    ///   "jsonrpc": "2.0",
    ///   "id": 1,
    ///   "method": "simulateTransaction",
    ///   "params": [
    ///     "TransactionDataHere",
    ///     {
    ///       "sigVerify": true,
    ///       "replaceRecentBlockhash": true,
    ///       "encoding": "base64",
    ///       "innerInstructions": true
    ///     }
    ///   ]
    /// }
    /// ```
    ///
    /// ## Example Response
    /// ```json
    /// {
    ///   "jsonrpc": "2.0",
    ///   "id": 1,
    ///   "result": {
    ///     "err": null,
    ///     "logs": ["Log output"],
    ///     "accounts": [null, {}],
    ///     "unitsConsumed": 12345,
    ///     "returnData": {
    ///       "programId": "ProgramIDHere",
    ///       "data": ["returnDataHere", "base64"]
    ///     },
    ///     "innerInstructions": [{
    ///       "index": 0,
    ///       "instructions": [{ "parsed": { "programIdIndex": 0 } }]
    ///     }],
    ///     "replacementBlockhash": "BlockhashHere"
    ///   }
    /// }
    /// ```
    ///
    /// ## Errors
    /// - Returns an error if the transaction simulation fails due to invalid data or other issues.
    ///
    /// # Notes
    /// - This method simulates the transaction locally and does not affect the actual blockchain state.
    /// - The `sigVerify` flag determines whether the transaction's signature should be verified during the simulation.
    /// - The `replaceRecentBlockhash` flag allows the simulation to use the most recent blockhash for the transaction.
    ///
    /// # See Also
    /// - `getTransactionStatus`
    #[rpc(meta, name = "simulateTransaction")]
    fn simulate_transaction(
        &self,
        meta: Self::Metadata,
        data: String,
        config: Option<RpcSimulateTransactionConfig>,
    ) -> BoxFuture<Result<RpcResponse<RpcSimulateTransactionResult>>>;

    /// Retrieves the minimum ledger slot.
    ///
    /// This RPC method returns the minimum ledger slot, which is the smallest slot number that
    /// contains some data or transaction. It is useful for understanding the earliest point in the
    /// blockchain's history where data is available.
    ///
    /// ## Parameters
    /// - None.
    ///
    /// ## Returns
    /// The minimum ledger slot as an integer representing the earliest slot where data is available.
    ///
    /// ## Example Request
    /// ```json
    /// {
    ///   "jsonrpc": "2.0",
    ///   "id": 1,
    ///   "method": "minimumLedgerSlot",
    ///   "params": []
    /// }
    /// ```
    ///
    /// ## Example Response
    /// ```json
    /// {
    ///   "jsonrpc": "2.0",
    ///   "id": 1,
    ///   "result": 123456
    /// }
    /// ```
    ///
    /// ## Errors
    /// - Returns an error if the ledger slot retrieval fails.
    ///
    /// # Notes
    /// - The returned slot is typically the earliest slot that contains useful data for the ledger.
    ///
    /// # See Also
    /// - `getSlot`
    #[rpc(meta, name = "minimumLedgerSlot")]
    fn minimum_ledger_slot(&self, meta: Self::Metadata) -> BoxFuture<Result<Slot>>;

    /// Retrieves the details of a block in the blockchain.
    ///
    /// This RPC method fetches a block's details, including its transactions and associated metadata,
    /// given a specific slot number. The response includes information like the block's hash, previous
    /// block hash, rewards, transactions, and more.
    ///
    /// ## Parameters
    /// - `slot`: The slot number of the block you want to retrieve. This is the block's position in the
    ///   chain.
    /// - `config`: Optional configuration for the block retrieval. This allows you to customize the
    ///   encoding and details returned in the response (e.g., full transaction details, rewards, etc.).
    ///
    /// ## Returns
    /// A `UiConfirmedBlock` containing the block's information, such as the block's hash, previous block
    /// hash, and an optional list of transactions and rewards. If no block is found for the provided slot,
    /// the response will be `None`.
    ///
    /// ## Example Request
    /// ```json
    /// {
    ///   "jsonrpc": "2.0",
    ///   "id": 1,
    ///   "method": "getBlock",
    ///   "params": [123456, {"encoding": "json", "transactionDetails": "full"}]
    /// }
    /// ```
    ///
    /// ## Example Response
    /// ```json
    /// {
    ///   "jsonrpc": "2.0",
    ///   "id": 1,
    ///   "result": {
    ///     "previousBlockhash": "abc123",
    ///     "blockhash": "def456",
    ///     "parentSlot": 123455,
    ///     "transactions": [ ... ],
    ///     "rewards": [ ... ],
    ///     "blockTime": 1620000000,
    ///     "blockHeight": 1000
    ///   }
    /// }
    /// ```
    ///
    /// ## Errors
    /// - Returns an error if the block cannot be found for the specified slot.
    /// - Returns an error if there is an issue with the configuration options provided.
    ///
    /// # Notes
    /// - The `transactionDetails` field in the configuration can be used to specify the level of detail
    ///   you want for transactions within the block (e.g., full transaction data, only signatures, etc.).
    /// - The block's `blockhash` and `previousBlockhash` are crucial for navigating through the blockchain's
    ///   history.
    ///
    /// # See Also
    /// - `getSlot`, `getBlockHeight`
    #[rpc(meta, name = "getBlock")]
    fn get_block(
        &self,
        meta: Self::Metadata,
        slot: Slot,
        config: Option<RpcEncodingConfigWrapper<RpcBlockConfig>>,
    ) -> BoxFuture<Result<Option<UiConfirmedBlock>>>;

    /// Retrieves the timestamp for a block, given its slot number.
    ///
    /// This RPC method fetches the timestamp of the block associated with a given slot. The timestamp
    /// represents the time at which the block was created.
    ///
    /// ## Parameters
    /// - `slot`: The slot number of the block you want to retrieve the timestamp for. This is the block's
    ///   position in the chain.
    ///
    /// ## Returns
    /// A `UnixTimestamp` containing the block's creation time in seconds since the Unix epoch. If no
    /// block exists for the provided slot, the response will be `None`.
    ///
    /// ## Example Request
    /// ```json
    /// {
    ///   "jsonrpc": "2.0",
    ///   "id": 1,
    ///   "method": "getBlockTime",
    ///   "params": [123456]
    /// }
    /// ```
    ///
    /// ## Example Response
    /// ```json
    /// {
    ///   "jsonrpc": "2.0",
    ///   "id": 1,
    ///   "result": 1752080472
    /// }
    /// ```
    ///
    /// ## Errors
    /// - Returns an error if there is an issue with the provided slot or if the slot is invalid.
    ///
    /// # Notes
    /// - The returned `UnixTimestamp` represents the time in seconds since the Unix epoch (1970-01-01 00:00:00 UTC).
    /// - If the block for the given slot has not been processed or does not exist, the response will be `None`.
    ///
    /// # See Also
    /// - `getBlock`, `getSlot`, `getBlockHeight`
    #[rpc(meta, name = "getBlockTime")]
    fn get_block_time(
        &self,
        meta: Self::Metadata,
        slot: Slot,
    ) -> BoxFuture<Result<Option<UnixTimestamp>>>;

    /// Retrieves a list of slot numbers starting from a given `start_slot`.
    ///
    /// This RPC method fetches a sequence of block slots starting from the specified `start_slot`
    /// and continuing until a defined `end_slot` (if provided). If no `end_slot` is specified,
    /// it will return all blocks from the `start_slot` onward.
    ///
    /// ## Parameters
    /// - `start_slot`: The slot number from which to begin retrieving blocks.
    /// - `wrapper`: An optional parameter that can either specify an `end_slot` or contain a configuration
    ///   (`RpcContextConfig`) to define additional context settings such as commitment and minimum context slot.
    /// - `config`: An optional configuration for additional context parameters like commitment and minimum context slot.
    ///
    /// ## Returns
    /// A list of slot numbers, representing the sequence of blocks starting from `start_slot`.
    /// The returned slots are in ascending order. If no blocks are found, the response will be an empty list.
    ///
    /// ## Example Request
    /// ```json
    /// {
    ///   "jsonrpc": "2.0",
    ///   "id": 1,
    ///   "method": "getBlocks",
    ///   "params": [123456, {"endSlotOnly": 123500}, {"commitment": "finalized"}]
    /// }
    /// ```
    ///
    /// ## Example Response
    /// ```json
    /// {
    ///   "jsonrpc": "2.0",
    ///   "id": 1,
    ///   "result": [123456, 123457, 123458, 123459]
    /// }
    /// ```
    ///
    /// ## Errors
    /// - Returns an error if the provided `start_slot` is invalid or if there is an issue processing the request.
    ///
    /// # Notes
    /// - The response will return all blocks starting from the `start_slot` and up to the `end_slot` if specified.
    ///   If no `end_slot` is provided, the server will return all available blocks starting from `start_slot`.
    /// - The `commitment` setting determines the level of finality for the blocks returned (e.g., "finalized", "confirmed", etc.).
    ///
    /// # See Also
    /// - `getBlock`, `getSlot`, `getBlockTime`
    #[rpc(meta, name = "getBlocks")]
    fn get_blocks(
        &self,
        meta: Self::Metadata,
        start_slot: Slot,
        wrapper: Option<RpcBlocksConfigWrapper>,
        config: Option<RpcContextConfig>,
    ) -> BoxFuture<Result<Vec<Slot>>>;

    /// Retrieves a limited list of block slots starting from a given `start_slot`.
    ///
    /// This RPC method fetches a sequence of block slots starting from the specified `start_slot`,
    /// but limits the number of blocks returned to the specified `limit`. This is useful when you want
    /// to quickly retrieve a small number of blocks from a specific point in the blockchain.
    ///
    /// ## Parameters
    /// - `start_slot`: The slot number from which to begin retrieving blocks.
    /// - `limit`: The maximum number of block slots to return. This limits the size of the response.
    /// - `config`: An optional configuration for additional context parameters like commitment and minimum context slot.
    ///
    /// ## Returns
    /// A list of slot numbers, representing the sequence of blocks starting from `start_slot`, up to the specified `limit`.
    /// If fewer blocks are available, the response will contain only the available blocks.
    ///
    /// ## Example Request
    /// ```json
    /// {
    ///   "jsonrpc": "2.0",
    ///   "id": 1,
    ///   "method": "getBlocksWithLimit",
    ///   "params": [123456, 5, {"commitment": "finalized"}]
    /// }
    /// ```
    ///
    /// ## Example Response
    /// ```json
    /// {
    ///   "jsonrpc": "2.0",
    ///   "id": 1,
    ///   "result": [123456, 123457, 123458, 123459, 123460]
    /// }
    /// ```
    ///
    /// ## Errors
    /// - Returns an error if the provided `start_slot` is invalid, if the `limit` is zero, or if there is an issue processing the request.
    ///
    /// # Notes
    /// - The response will return up to the specified `limit` number of blocks starting from `start_slot`.
    /// - If the blockchain contains fewer than the requested number of blocks, the response will contain only the available blocks.
    /// - The `commitment` setting determines the level of finality for the blocks returned (e.g., "finalized", "confirmed", etc.).
    ///
    /// # See Also
    /// - `getBlocks`, `getBlock`, `getSlot`
    #[rpc(meta, name = "getBlocksWithLimit")]
    fn get_blocks_with_limit(
        &self,
        meta: Self::Metadata,
        start_slot: Slot,
        limit: usize,
        config: Option<RpcContextConfig>,
    ) -> BoxFuture<Result<Vec<Slot>>>;

    /// Retrieves the details of a specific transaction by its signature.
    ///
    /// This RPC method allows clients to fetch a previously confirmed transaction
    /// along with its metadata. It supports multiple encoding formats and lets you
    /// optionally limit which transaction versions are returned.
    ///
    /// ## Parameters
    /// - `signature`: The base-58 encoded signature of the transaction to fetch.
    /// - `config` (optional): Configuration for the encoding, commitment level, and supported transaction version.
    ///
    /// ## Returns
    /// If the transaction is found, returns an object containing:
    /// - `slot`: The slot in which the transaction was confirmed.
    /// - `blockTime`: The estimated production time of the block containing the transaction (in Unix timestamp).
    /// - `transaction`: The transaction itself, including all metadata such as status, logs, and account changes.
    ///
    /// Returns `null` if the transaction is not found.
    ///
    /// ## Example Request
    /// ```json
    /// {
    ///   "jsonrpc": "2.0",
    ///   "id": 1,
    ///   "method": "getTransaction",
    ///   "params": [
    ///     "5YwKXNYCnbAednZcJ2Qu9swiyWLUWaKkTZb2tFCSM1uCEmFHe5zoHQaKzwX4e6RGXkPRqRpxwWBLTeYEGqZtA6nW",
    ///     {
    ///       "encoding": "jsonParsed",
    ///       "commitment": "finalized",
    ///       "maxSupportedTransactionVersion": 0
    ///     }
    ///   ]
    /// }
    /// ```
    ///
    /// ## Example Response
    /// ```json
    /// {
    ///   "jsonrpc": "2.0",
    ///   "id": 1,
    ///   "result": {
    ///     "slot": 175512345,
    ///     "blockTime": 1702345678,
    ///     "transaction": {
    ///       "version": 0,
    ///       "transaction": {
    ///         "message": { ... },
    ///         "signatures": [ ... ]
    ///       },
    ///       "meta": {
    ///         "err": null,
    ///         "status": { "Ok": null },
    ///         ...
    ///       }
    ///     }
    ///   }
    /// }
    /// ```
    ///
    /// ## Errors
    /// - Returns an error if the signature is invalid or if there is a backend failure.
    /// - Returns `null` if the transaction is not found (e.g., dropped or not yet confirmed).
    ///
    /// # Notes
    /// - The `encoding` field supports formats like `base64`, `base58`, `json`, and `jsonParsed`.
    /// - If `maxSupportedTransactionVersion` is specified, transactions using a newer version will not be returned.
    /// - Depending on the commitment level, this method may or may not return the latest transactions.
    ///
    /// # See Also
    /// - `getSignatureStatuses`, `getConfirmedTransaction`, `getBlock`
    #[rpc(meta, name = "getTransaction")]
    fn get_transaction(
        &self,
        meta: Self::Metadata,
        signature_str: String,
        config: Option<RpcEncodingConfigWrapper<RpcTransactionConfig>>,
    ) -> BoxFuture<Result<Option<EncodedConfirmedTransactionWithStatusMeta>>>;

    /// Returns confirmed transaction signatures for transactions involving an address.
    ///
    /// This RPC method allows clients to look up historical transaction signatures
    /// that involved a given account address. The list is returned in reverse
    /// chronological order (most recent first) and can be paginated.
    ///
    /// ## Parameters
    /// - `address`: The base-58 encoded address to query.
    /// - `config` (optional): Configuration object with the following fields:
    ///   - `before`: Start search before this signature.
    ///   - `until`: Search until this signature (exclusive).
    ///   - `limit`: Maximum number of results to return (default: 1,000; max: 1,000).
    ///   - `commitment`: `confirmed` or `finalized` (default); `processed` is rejected.
    ///   - `minContextSlot`: The minimum slot that the query should be evaluated at.
    ///
    /// ## Returns
    /// A list of confirmed transaction summaries, each including:
    /// - `signature`: Transaction signature (base-58).
    /// - `slot`: The slot in which the transaction was confirmed.
    /// - `err`: If the transaction failed, an error object; otherwise `null`.
    /// - `memo`: Optional memo attached to the transaction.
    /// - `blockTime`: Approximate production time of the block containing the transaction (Unix timestamp).
    /// - `confirmationStatus`: `confirmed` or `finalized`.
    ///
    /// ## Example Request
    /// ```json
    /// {
    ///   "jsonrpc": "2.0",
    ///   "id": 1,
    ///   "method": "getSignaturesForAddress",
    ///   "params": [
    ///     "5ZJShu4hxq7gxcu1RUVUMhNeyPmnASvokhZ8QgxtzVzm",
    ///     {
    ///       "limit": 2,
    ///       "commitment": "confirmed"
    ///     }
    ///   ]
    /// }
    /// ```
    ///
    /// ## Example Response
    /// ```json
    /// {
    ///   "jsonrpc": "2.0",
    ///   "id": 1,
    ///   "result": [
    ///     {
    ///       "signature": "5VnFgjCwQoM2aBymRkdaV74ZKbbfUpR2zhfn9qN7shHPfLCXcfSBTfxhcuHsjVYz2UkAxw1cw6azS4qPGaKMyrjy",
    ///       "slot": 176012345,
    ///       "err": null,
    ///       "memo": null,
    ///       "blockTime": 1703456789,
    ///       "confirmationStatus": "finalized"
    ///     },
    ///     {
    ///       "signature": "3h1QfUHyjFdqLy5PSTLDmYqL2NhVLz9P9LtS43jJP3aNUv9yP1JWhnzMVg5crEXnEvhP6bLgRtbgi6Z1EGgdA1yF",
    ///       "slot": 176012344,
    ///       "err": null,
    ///       "memo": "example-memo",
    ///       "blockTime": 1703456770,
    ///       "confirmationStatus": "confirmed"
    ///     }
    ///   ]
    /// }
    /// ```
    ///
    /// ## Errors
    /// - Returns an error if the address is invalid or if the request exceeds internal limits.
    /// - May return fewer results than requested if pagination is constrained by chain history.
    ///
    /// # Notes
    /// - For full transaction details, use the returned signatures with `getTransaction`.
    /// - The default `limit` is 1,000 and is capped at 1,000.
    ///
    /// # See Also
    /// - `getTransaction`, `getConfirmedSignaturesForAddress2` (legacy)
    #[rpc(meta, name = "getSignaturesForAddress")]
    fn get_signatures_for_address(
        &self,
        meta: Self::Metadata,
        address: String,
        config: Option<RpcSignaturesForAddressConfig>,
    ) -> BoxFuture<Result<Vec<RpcConfirmedTransactionStatusWithSignature>>>;

    /// Returns transactions involving an address in a single call.
    ///
    /// This Superbank-compatible custom method collapses the common
    /// `getSignaturesForAddress` + N `getTransaction` pattern into one request.
    /// Depending on `transactionDetails` it returns either signature metadata
    /// (`signatures`, default) or fully encoded transactions (`full`), along
    /// with a `paginationToken` cursor for fetching subsequent pages.
    ///
    /// ## Parameters
    /// - `address`: The base-58 encoded address to query.
    /// - `config` (optional): see [`RpcGetTransactionsForAddressConfig`]
    ///
    /// ## Returns
    /// An object `{ "data": [...], "paginationToken": <string|null> }`. In
    /// `signatures` mode each entry contains `signature`, `slot`,
    /// `transactionIndex`, `err`, `memo`, `blockTime`, and
    /// `confirmationStatus`. In `full` mode each entry contains `slot`,
    /// `transactionIndex`, `blockTime`, `transaction`, `meta`, and `version`.
    ///
    /// # Notes
    /// - Initial version is served from the local ledger only (no remote fan-out)
    ///   see `SurfnetSvmLocker::get_transactions_for_address`.
    /// - `paginationToken` is the cursor's signature, `null` if there are no more results.
    /// - `limit` defaults to and is capped at 1000 for `signatures` and 100 for
    ///   `full`.
    ///
    /// # See Also
    /// - `getSignaturesForAddress`, `getTransaction`
    #[rpc(meta, name = "getTransactionsForAddress")]
    fn get_transactions_for_address(
        &self,
        meta: Self::Metadata,
        address: String,
        config: Option<RpcGetTransactionsForAddressConfig>,
    ) -> BoxFuture<Result<RpcTransactionsForAddressResult>>;

    /// Returns the slot of the lowest confirmed block that has not been purged from the ledger.
    ///
    /// This RPC method is useful for determining the oldest block that is still available
    /// from the node. Blocks before this slot have likely been purged and are no longer accessible
    /// for queries such as `getBlock`, `getTransaction`, etc.
    ///
    /// ## Parameters
    /// None.
    ///
    /// ## Returns
    /// A single integer representing the first available slot (block) that has not been purged.
    ///
    /// ## Example Request
    /// ```json
    /// {
    ///   "jsonrpc": "2.0",
    ///   "id": 1,
    ///   "method": "getFirstAvailableBlock",
    ///   "params": []
    /// }
    /// ```
    ///
    /// ## Example Response
    /// ```json
    /// {
    ///   "jsonrpc": "2.0",
    ///   "id": 1,
    ///   "result": 146392340
    /// }
    /// ```
    ///
    /// ## Errors
    /// - Returns an error if the node is not fully initialized or if the ledger is inaccessible.
    ///
    /// # Notes
    /// - This value is typically useful for pagination or historical data indexing.
    /// - This slot may increase over time as the node prunes old ledger data.
    ///
    /// # See Also
    /// - `getBlock`, `getBlockTime`, `minimumLedgerSlot`
    #[rpc(meta, name = "getFirstAvailableBlock")]
    fn get_first_available_block(&self, meta: Self::Metadata) -> BoxFuture<Result<Slot>>;

    /// Returns the latest blockhash and associated metadata needed to sign and send a transaction.
    ///
    /// This method is essential for transaction construction. It provides the most recent
    /// blockhash that should be included in a transaction to be considered valid. It may
    /// also include metadata such as the last valid block height and the minimum context slot.
    ///
    /// ## Parameters
    /// - `config` *(optional)*: Optional context settings, such as commitment level and minimum slot.
    ///
    /// ## Returns
    /// A JSON object containing the recent blockhash, last valid block height,
    /// and the context slot of the response.
    ///
    /// ## Example Request
    /// ```json
    /// {
    ///   "jsonrpc": "2.0",
    ///   "id": 1,
    ///   "method": "getLatestBlockhash",
    ///   "params": [
    ///     {
    ///       "commitment": "confirmed"
    ///     }
    ///   ]
    /// }
    /// ```
    ///
    /// ## Example Response
    /// ```json
    /// {
    ///   "jsonrpc": "2.0",
    ///   "result": {
    ///     "context": {
    ///       "slot": 18123942
    ///     },
    ///     "value": {
    ///       "blockhash": "9Xc7XmXmpRmFAqMQUvn2utY5BJeXFY2ZHMxu2fbjZkfy",
    ///       "lastValidBlockHeight": 18123971
    ///     }
    ///   },
    ///   "id": 1
    /// }
    /// ```
    ///
    /// ## Errors
    /// - Returns an error if the node is behind or if the blockhash cache is temporarily unavailable.
    ///
    /// # Notes
    /// - Transactions must include a recent blockhash to be accepted.
    /// - The blockhash will expire after a certain number of slots (around 150 slots typically).
    ///
    /// # See Also
    /// - `sendTransaction`, `simulateTransaction`, `requestAirdrop`
    #[rpc(meta, name = "getLatestBlockhash")]
    fn get_latest_blockhash(
        &self,
        meta: Self::Metadata,
        config: Option<RpcContextConfig>,
    ) -> Result<RpcResponse<RpcBlockhash>>;

    /// Checks if a given blockhash is still valid for transaction inclusion.
    ///
    /// This method can be used to determine whether a specific blockhash can still
    /// be used in a transaction. Blockhashes expire after approximately 150 slots,
    /// and transactions that reference an expired blockhash will be rejected.
    ///
    /// ## Parameters
    /// - `blockhash`: A base-58 encoded string representing the blockhash to validate.
    /// - `config` *(optional)*: Optional context configuration such as commitment level or minimum context slot.
    ///
    /// ## Returns
    /// A boolean value wrapped in a `RpcResponse`:
    /// - `true` if the blockhash is valid and usable.
    /// - `false` if the blockhash has expired or is unknown to the node.
    ///
    /// ## Example Request
    /// ```json
    /// {
    ///   "jsonrpc": "2.0",
    ///   "id": 1,
    ///   "method": "isBlockhashValid",
    ///   "params": [
    ///     "9Xc7XmXmpRmFAqMQUvn2utY5BJeXFY2ZHMxu2fbjZkfy",
    ///     {
    ///       "commitment": "confirmed"
    ///     }
    ///   ]
    /// }
    /// ```
    ///
    /// ## Example Response
    /// ```json
    /// {
    ///   "jsonrpc": "2.0",
    ///   "result": {
    ///     "context": {
    ///       "slot": 18123945
    ///     },
    ///     "value": true
    ///   },
    ///   "id": 1
    /// }
    /// ```
    ///
    /// ## Errors
    /// - Returns an error if the node is unable to validate the blockhash (e.g., blockhash not found).
    ///
    /// # Notes
    /// - This endpoint is useful for transaction retries or for validating manually constructed transactions.
    ///
    /// # See Also
    /// - `getLatestBlockhash`, `sendTransaction`
    #[rpc(meta, name = "isBlockhashValid")]
    fn is_blockhash_valid(
        &self,
        meta: Self::Metadata,
        blockhash: String,
        config: Option<RpcContextConfig>,
    ) -> Result<RpcResponse<bool>>;

    /// Returns the estimated fee required to submit a given transaction message.
    ///
    /// This method takes a base64-encoded `Message` (the serialized form of a transaction's message),
    /// and returns the fee in lamports that would be charged for processing that message,
    /// assuming it was submitted as a transaction.
    ///
    /// ## Parameters
    /// - `data`: A base64-encoded string of the binary-encoded `Message`.
    /// - `config` *(optional)*: Optional context configuration such as commitment level or minimum context slot.
    ///
    /// ## Returns
    /// A `RpcResponse` wrapping an `Option<u64>`:
    /// - `Some(fee)` if the fee could be calculated for the given message.
    /// - `None` if the fee could not be determined (e.g., due to invalid inputs or expired blockhash).
    ///
    /// ## Example Request
    /// ```json
    /// {
    ///   "jsonrpc": "2.0",
    ///   "id": 1,
    ///   "method": "getFeeForMessage",
    ///   "params": [
    ///     "Af4F...base64-encoded-message...==",
    ///     {
    ///       "commitment": "processed"
    ///     }
    ///   ]
    /// }
    /// ```
    ///
    /// ## Example Response
    /// ```json
    /// {
    ///   "jsonrpc": "2.0",
    ///   "result": {
    ///     "context": {
    ///       "slot": 19384722
    ///     },
    ///     "value": 5000
    ///   },
    ///   "id": 1
    /// }
    /// ```
    ///
    /// ## Errors
    /// - Returns an error if the input is not a valid message.
    /// - Returns `null` (i.e., `None`) if the fee cannot be determined.
    ///
    /// # Notes
    /// - This method is useful for estimating fees before submitting transactions.
    /// - It helps users decide whether to rebroadcast or update a transaction.
    /// - The fee covers the base signature fee plus the prioritization fee the message requests.
    ///
    /// # See Also
    /// - `sendTransaction`, `simulateTransaction`
    #[rpc(meta, name = "getFeeForMessage")]
    fn get_fee_for_message(
        &self,
        meta: Self::Metadata,
        data: String,
        config: Option<RpcContextConfig>,
    ) -> BoxFuture<Result<RpcResponse<Option<u64>>>>;

    /// Returns the current minimum delegation amount required for a stake account.
    ///
    /// This method provides the minimum number of lamports that must be delegated
    /// in order to be considered active in the staking system. It helps users determine
    /// the minimum threshold to avoid their stake being considered inactive or rent-exempt only.
    ///
    /// ## Parameters
    /// - `config` *(optional)*: Optional context configuration including commitment level or minimum context slot.
    ///
    /// ## Returns
    /// A `RpcResponse` containing a `u64` value indicating the minimum required lamports for stake delegation.
    ///
    /// ## Example Request
    /// ```json
    /// {
    ///   "jsonrpc": "2.0",
    ///   "id": 1,
    ///   "method": "getStakeMinimumDelegation",
    ///   "params": [
    ///     {
    ///       "commitment": "finalized"
    ///     }
    ///   ]
    /// }
    /// ```
    ///
    /// ## Example Response
    /// ```json
    /// {
    ///   "jsonrpc": "2.0",
    ///   "result": {
    ///     "context": {
    ///       "slot": 21283712
    ///     },
    ///     "value": 10000000
    ///   },
    ///   "id": 1
    /// }
    /// ```
    ///
    /// # Notes
    /// - This value may change over time due to protocol updates or inflation.
    /// - Stake accounts with a delegated amount below this value may not earn rewards.
    ///
    /// # See Also
    /// - `getStakeActivation`, `getInflationReward`, `getEpochInfo`
    #[rpc(meta, name = "getStakeMinimumDelegation")]
    fn get_stake_minimum_delegation(
        &self,
        meta: Self::Metadata,
        config: Option<RpcContextConfig>,
    ) -> Result<RpcResponse<u64>>;

    /// Returns recent prioritization fees for one or more accounts.
    ///
    /// This method is useful for estimating the prioritization fee required
    /// for a transaction to be included quickly in a block. It returns the
    /// most recent prioritization fee paid by each account provided.
    ///
    /// ## Parameters
    /// - `pubkey_strs` *(optional)*: A list of base-58 encoded account public keys (as strings).
    ///   If omitted, the node may return a default or empty set.
    ///
    /// ## Returns
    /// A list of `RpcPrioritizationFee` entries, each containing the slot and the fee paid
    /// to prioritize transactions.
    ///
    /// ## Example Request
    /// ```json
    /// {
    ///   "jsonrpc": "2.0",
    ///   "id": 1,
    ///   "method": "getRecentPrioritizationFees",
    ///   "params": [
    ///     [
    ///       "9xz7uXmf3CjFWW5E8v9XJXuGzTZ2V7UtEG1epF2Tt6TL"
    ///     ]
    ///   ]
    /// }
    /// ```
    ///
    /// ## Example Response
    /// ```json
    /// {
    ///   "jsonrpc": "2.0",
    ///   "result": [
    ///     {
    ///       "slot": 21458900,
    ///       "prioritizationFee": 5000
    ///     }
    ///   ],
    ///   "id": 1
    /// }
    /// ```
    ///
    /// # Notes
    /// - The prioritization fee helps validators prioritize transactions for inclusion in blocks.
    /// - These fees are dynamic and can vary significantly depending on network congestion.
    ///
    /// # See Also
    /// - `getFeeForMessage`, `simulateTransaction`
    #[rpc(meta, name = "getRecentPrioritizationFees")]
    fn get_recent_prioritization_fees(
        &self,
        meta: Self::Metadata,
        pubkey_strs: Option<Vec<String>>,
    ) -> BoxFuture<Result<Vec<RpcPrioritizationFee>>>;
}

#[derive(Clone)]
pub struct SurfpoolFullRpc;
impl Full for SurfpoolFullRpc {
    type Metadata = Option<RunloopContext>;

    fn get_inflation_reward(
        &self,
        meta: Self::Metadata,
        address_strs: Vec<String>,
        config: Option<RpcEpochConfig>,
    ) -> BoxFuture<Result<Vec<Option<RpcInflationReward>>>> {
        Box::pin(async move {
            verify_input_count(address_strs.len(), MAX_GET_INFLATION_REWARD_ADDRESSES)?;
            let svm_locker = meta.get_svm_locker()?;

            let current_epoch = svm_locker.get_epoch_info().epoch;
            if let Some(epoch) = config.as_ref().and_then(|config| config.epoch) {
                if epoch > current_epoch {
                    return Err(Error::invalid_params(
                        "Invalid epoch. Epoch is larger that current epoch",
                    ));
                }
            };

            svm_locker.read_slot(
                config.as_ref().and_then(|config| config.commitment),
                config.as_ref().and_then(|config| config.min_context_slot),
            )?;

            let pubkeys = address_strs
                .iter()
                .map(|addr| verify_pubkey(addr))
                .collect::<std::result::Result<Vec<Pubkey>, SurfpoolError>>()?;

            meta.with_svm_reader(|svm_reader| {
                pubkeys
                    .iter()
                    .map(|_| {
                        Some(RpcInflationReward {
                            amount: 0,
                            commission: None,
                            commission_bps: None,
                            effective_slot: svm_reader.get_latest_absolute_slot(),
                            epoch: svm_reader.latest_epoch_info().epoch,
                            post_balance: 0,
                        })
                    })
                    .collect()
            })
            .map_err(Into::into)
        })
    }

    fn get_cluster_nodes(&self, meta: Self::Metadata) -> Result<Vec<RpcContactInfo>> {
        let (gossip, tpu, tpu_quic, rpc, pubsub) = if let Some(ctx) = meta {
            let config = ctx.rpc_config;
            let to_socket = |port: u16| -> Option<std::net::SocketAddr> {
                format!("{}:{}", config.bind_host, port).parse().ok()
            };
            // A surfnet with a secret path runs no TPU QUIC server.
            let tpu_quic = match config.secret_path {
                Some(_) => None,
                None => to_socket(config.tpu_quic_port),
            };
            (
                to_socket(config.gossip_port),
                to_socket(config.tpu_port),
                tpu_quic,
                to_socket(config.bind_port),
                to_socket(config.ws_port),
            )
        } else {
            (None, None, None, None, None)
        };

        Ok(vec![RpcContactInfo {
            pubkey: SURFPOOL_IDENTITY_PUBKEY.to_string(),
            client_id: None,
            gossip,
            tvu: None,
            tpu,
            tpu_quic,
            tpu_forwards: None,
            tpu_forwards_quic: None,
            tpu_vote: None,
            serve_repair: None,
            rpc,
            pubsub,
            version: None,
            feature_set: None,
            shred_version: None,
        }])
    }

    fn get_recent_performance_samples(
        &self,
        meta: Self::Metadata,
        limit: Option<usize>,
    ) -> Result<Vec<RpcPerfSample>> {
        let limit = limit.unwrap_or(720);
        if limit > 720 {
            return Err(Error::invalid_params("Invalid limit; max 720"));
        }

        meta.with_svm_reader(|svm_reader| {
            svm_reader
                .perf_samples
                .iter()
                .take(limit)
                .cloned()
                .collect::<Vec<_>>()
        })
        .map_err(Into::into)
    }

    fn get_signature_statuses(
        &self,
        meta: Self::Metadata,
        signature_strs: Vec<String>,
        config: Option<RpcSignatureStatusConfig>,
    ) -> BoxFuture<Result<RpcResponse<Vec<Option<TransactionStatus>>>>> {
        if let Err(e) =
            verify_input_count(signature_strs.len(), MAX_GET_SIGNATURE_STATUSES_QUERY_ITEMS)
        {
            return e.into();
        }
        let search_transaction_history = config
            .map(|config| config.search_transaction_history)
            .unwrap_or(false);
        let signatures = match signature_strs
            .iter()
            .map(|s| {
                Signature::from_str(s)
                    .map_err(|e| SurfpoolError::invalid_signature(s, e.to_string()))
            })
            .collect::<std::result::Result<Vec<Signature>, SurfpoolError>>()
        {
            Ok(sigs) => sigs,
            Err(e) => return e.into(),
        };

        let SurfnetRpcContext {
            svm_locker,
            remote_ctx,
        } = match meta.get_rpc_context(()) {
            Ok(res) => res,
            Err(e) => return e.into(),
        };
        let remote_client = if search_transaction_history {
            remote_ctx.map(|(remote_client, _)| remote_client)
        } else {
            None
        };

        Box::pin(async move {
            // Capture the context slot once at the beginning to ensure consistency
            // across all signature lookups, even if the slot advances during the loop
            let read = svm_locker.read_slot(Some(CommitmentConfig::processed()), None)?;

            let mut responses = Vec::with_capacity(signatures.len());
            for signature in signatures.into_iter() {
                let res = svm_locker
                    .get_transaction(&remote_client, &signature, get_default_transaction_config())
                    .await?;

                let mut status = res.map_some_transaction_status();
                if let Some(confirmation_status) =
                    status.as_ref().and_then(|s| s.confirmation_status.as_ref())
                {
                    if confirmation_status.eq(&TransactionConfirmationStatus::Processed) {
                        // If the transaction is only processed, we cannot be sure it won't be dropped
                        // before being confirmed. So we return None in this case to match the behavior
                        // of a real Solana node.
                        status = None;
                    }
                }
                responses.push(status);
            }
            Ok(read.respond(responses))
        })
    }

    fn get_max_retransmit_slot(&self, meta: Self::Metadata) -> Result<Slot> {
        meta.with_svm_reader(|svm_reader| svm_reader.get_latest_absolute_slot())
            .map_err(Into::into)
    }

    fn get_max_shred_insert_slot(&self, meta: Self::Metadata) -> Result<Slot> {
        meta.with_svm_reader(|svm_reader| svm_reader.get_latest_absolute_slot())
            .map_err(Into::into)
    }

    fn request_airdrop(
        &self,
        meta: Self::Metadata,
        pubkey_str: String,
        lamports: u64,
        _config: Option<RpcRequestAirdropConfig>,
    ) -> Result<String> {
        let pubkey = verify_pubkey(&pubkey_str)?;
        let Some(ctx) = meta else {
            return Err(SurfpoolError::missing_context().into());
        };
        let svm_locker = ctx.svm_locker;
        let (reply_tx, reply_rx) = crossbeam_channel::bounded(1);
        let task = SerialVmMutationTask::new(move || {
            Box::pin(async move {
                let result = svm_locker
                    .airdrop(&pubkey, lamports)
                    .map_err(Error::from)
                    .and_then(|result| {
                        result.map_err(|err| {
                            Error::invalid_params(format!("failed to send transaction: {err:?}"))
                        })
                    })
                    .map(|result| result.signature.to_string());
                let should_produce_block = result.is_ok();
                let _ = reply_tx.send(result);
                if should_produce_block {
                    SerialVmMutationResult::ProduceBlock
                } else {
                    SerialVmMutationResult::NoBlock
                }
            })
        });
        ctx.simnet_commands_tx
            .send(SimnetCommand::ProcessSerialVmMutation(task))
            .map_err(|_| RpcCustomError::NodeUnhealthy {
                num_slots_behind: None,
            })?;

        reply_rx.recv().map_err(|_| RpcCustomError::NodeUnhealthy {
            num_slots_behind: None,
        })?
    }

    fn send_transaction(
        &self,
        meta: Self::Metadata,
        data: String,
        config: Option<SurfpoolRpcSendTransactionConfig>,
    ) -> BoxFuture<Result<String>> {
        Box::pin(async move {
            #[cfg(feature = "prometheus")]
            let rpc_start = std::time::Instant::now();

            let config = config.unwrap_or_default();
            let transaction = decode_rpc_versioned_transaction(data, config.base.encoding)?;
            let signature = transaction.signatures()[0];
            // Preflight and error reports read a copy, as the runloop takes the transaction.
            let tx = VersionedTransaction {
                signatures: transaction.signatures().to_vec(),
                message: transaction.get_message().message.clone(),
            };

            let Some(ctx) = meta else {
                return Err(RpcCustomError::NodeUnhealthy {
                    num_slots_behind: None,
                }
                .into());
            };

            let preflight_commitment = CommitmentConfig {
                commitment: if config.base.skip_preflight {
                    CommitmentLevel::Processed
                } else {
                    config.base.preflight_commitment.unwrap_or_default()
                },
            };
            ctx.svm_locker
                .read_slot(Some(preflight_commitment), config.base.min_context_slot)?;

            if !config.base.skip_preflight {
                // Agave verifies the signatures, then simulates at the preflight bank: lifetime
                // (blockhash or durable nonce) first, then a status cache that holds only the
                // slots up to the bank's own. A duplicate that bank cannot see yet passes, and the
                // runloop drops it. A transaction's full lifetime check (its nonce account may
                // still be on the datasource) runs in the runloop after its accounts load; here it
                // only decides a duplicate, whose accounts are local since it ran.
                let preflight_error = ctx.svm_locker.with_svm_reader(|svm_reader| {
                    let sigverify = !config
                        .skip_sig_verify
                        .unwrap_or(svm_reader.skip_signature_verification);
                    let duplicate = svm_reader.processed_slot(&tx).is_some_and(|slot| {
                        slot <= svm_reader.slot_for_commitment(&preflight_commitment)
                    });
                    if sigverify && tx.verify_with_results().contains(&false) {
                        Some(TransactionError::SignatureFailure)
                    } else if !svm_reader.is_blockhash_visible_at(
                        tx.message.recent_blockhash(),
                        &preflight_commitment,
                    ) || (duplicate && !svm_reader.validate_transaction_blockhash(&tx))
                    {
                        Some(TransactionError::BlockhashNotFound)
                    } else if duplicate {
                        Some(TransactionError::AlreadyProcessed)
                    } else {
                        None
                    }
                });
                if let Some(error) = preflight_error {
                    return Err(Error {
                        data: Some(
                            serde_json::to_value(get_simulate_transaction_result(
                                TransactionMetadata::default(),
                                None,
                                Some(error.clone()),
                                None,
                                false,
                                &tx.message,
                                None,
                                Some(0),
                            ))
                            .map_err(|e| {
                                Error::invalid_params(format!(
                                    "Failed to serialize simulation result: {e}"
                                ))
                            })?,
                        ),
                        message: format!("Transaction simulation failed: {error}"),
                        code: jsonrpc_core::ErrorCode::ServerError(-32002),
                    });
                }
            }

            let (status_update_tx, status_update_rx) = crossbeam_channel::bounded(1);
            ctx.svm_locker.mark_transaction_pending(signature);
            if ctx
                .simnet_commands_tx
                .send(SimnetCommand::ProcessTransaction(
                    ctx.id,
                    transaction,
                    status_update_tx,
                    config.base.skip_preflight,
                    config.skip_sig_verify,
                ))
                .is_err()
            {
                ctx.svm_locker.mark_transaction_complete(&signature);
                return Err(RpcCustomError::NodeUnhealthy {
                    num_slots_behind: None,
                }
                .into());
            }

            let status_update = tokio::task::spawn_blocking(move || status_update_rx.recv())
                .await
                .map_err(|e| Error {
                    data: None,
                    message: format!("Failed to process transaction: {e}"),
                    code: jsonrpc_core::ErrorCode::ServerError(-32002),
                })?;

            match status_update {
                Ok(TransactionStatusEvent::SimulationFailure((error, metadata))) => {
                    #[cfg(feature = "prometheus")]
                    if let Some(m) = crate::telemetry::metrics() {
                        m.record_transaction(false, rpc_start.elapsed().as_millis() as u64);
                        m.record_rpc_request(
                            "sendTransaction",
                            rpc_start.elapsed().as_millis() as u64,
                        );
                    }
                    return Err(Error {
                        data: Some(
                            serde_json::to_value(get_simulate_transaction_result(
                                surfpool_tx_metadata_to_litesvm_tx_metadata(&metadata),
                                None,
                                Some(error.clone()),
                                None,
                                false,
                                &tx.message,
                                None, // No loaded addresses available in error reporting context
                                Some(metadata.loaded_accounts_data_size),
                            ))
                            .map_err(|e| {
                                Error::invalid_params(format!(
                                    "Failed to serialize simulation result: {e}"
                                ))
                            })?,
                        ),
                        message: format!(
                            "Transaction simulation failed: {}{}",
                            error,
                            if metadata.logs.is_empty() {
                                String::new()
                            } else {
                                format!(
                                    ": {} log messages:\n{}",
                                    metadata.logs.len(),
                                    metadata.logs.iter().map(|l| l.to_string()).join("\n")
                                )
                            }
                        ),
                        code: jsonrpc_core::ErrorCode::ServerError(-32002),
                    });
                }
                Ok(TransactionStatusEvent::ExecutionFailure(_)) => {
                    #[cfg(feature = "prometheus")]
                    if let Some(m) = crate::telemetry::metrics() {
                        m.record_transaction(false, rpc_start.elapsed().as_millis() as u64);
                    }
                }
                Ok(TransactionStatusEvent::VerificationFailure(signature)) => {
                    #[cfg(feature = "prometheus")]
                    if let Some(m) = crate::telemetry::metrics() {
                        m.record_transaction(false, rpc_start.elapsed().as_millis() as u64);
                        m.record_rpc_request(
                            "sendTransaction",
                            rpc_start.elapsed().as_millis() as u64,
                        );
                    }
                    return Err(Error {
                        data: None,
                        message: format!(
                            "Transaction verification failed for transaction {signature}"
                        ),
                        code: jsonrpc_core::ErrorCode::ServerError(-32002),
                    });
                }
                Err(e) => {
                    #[cfg(feature = "prometheus")]
                    if let Some(m) = crate::telemetry::metrics() {
                        m.record_transaction(false, rpc_start.elapsed().as_millis() as u64);
                        m.record_rpc_request(
                            "sendTransaction",
                            rpc_start.elapsed().as_millis() as u64,
                        );
                    }
                    return Err(Error {
                        data: None,
                        message: format!("Failed to process transaction: {e}"),
                        code: jsonrpc_core::ErrorCode::ServerError(-32002),
                    });
                }
                Ok(TransactionStatusEvent::Success(_)) => {
                    #[cfg(feature = "prometheus")]
                    if let Some(m) = crate::telemetry::metrics() {
                        m.record_transaction(true, rpc_start.elapsed().as_millis() as u64);
                    }
                }
            }

            #[cfg(feature = "prometheus")]
            if let Some(m) = crate::telemetry::metrics() {
                m.record_rpc_request("sendTransaction", rpc_start.elapsed().as_millis() as u64);
            }
            Ok(signature.to_string())
        })
    }

    fn simulate_transaction(
        &self,
        meta: Self::Metadata,
        data: String,
        config: Option<RpcSimulateTransactionConfig>,
    ) -> BoxFuture<Result<RpcResponse<RpcSimulateTransactionResult>>> {
        let config = config.unwrap_or_default();

        if config.sig_verify && config.replace_recent_blockhash {
            return SurfpoolError::sig_verify_replace_recent_blockhash_collision().into();
        }

        let mut tx = match decode_rpc_versioned_transaction(data, config.encoding) {
            Ok(tx) => into_versioned_transaction(tx),
            Err(e) => return Box::pin(async move { Err(e) }),
        };

        let SurfnetRpcContext {
            svm_locker,
            remote_ctx,
        } = match meta.get_rpc_context(CommitmentConfig::confirmed()) {
            Ok(res) => res,
            Err(e) => return e.into(),
        };

        Box::pin(async move {
            let loaded_addresses = svm_locker
                .get_loaded_addresses(&remote_ctx, &tx.message)
                .await?;
            let transaction_pubkeys = svm_locker.get_pubkeys_from_message(
                &tx.message,
                loaded_addresses.as_ref().map(|l| l.all_loaded_addresses()),
            );
            // Agave answers a requested account the transaction does not write from the bank, so
            // the requested accounts are loaded too: a forked surfnet fetches them like the
            // transaction's own. As in Agave, there can be no more of them than the transaction
            // has accounts, and each must be a valid address.
            let observed_pubkeys = match config.accounts.as_ref() {
                Some(accounts) => {
                    let number_of_accounts = transaction_pubkeys.len();
                    if accounts.addresses.len() > number_of_accounts {
                        return Err(Error::invalid_params(format!(
                            "Too many accounts provided; max {number_of_accounts}"
                        )));
                    }
                    verify_pubkeys(&accounts.addresses)?
                }
                None => vec![],
            };
            let pubkeys_to_load: Vec<Pubkey> = transaction_pubkeys
                .iter()
                .chain(&observed_pubkeys)
                .copied()
                .unique()
                .collect();

            svm_locker
                .get_multiple_accounts(&remote_ctx, &pubkeys_to_load, None)
                .await?;

            // Convert TransactionLoadedAddresses to LoadedAddresses before it gets consumed
            let loaded_addresses_data = loaded_addresses
                .as_ref()
                .map(|la| la.loaded_addresses())
                .unwrap_or_default();

            // Like Agave's simulation bank: the context slot, the replacement blockhash and the
            // simulated state come from one guard, taken once the accounts are loaded.
            let (read, replacement_blockhash, tx_message, simulation, balances, observed_state) =
                svm_locker.with_svm_reader(|svm_reader| {
                    let read = svm_reader.read_slot(config.commitment, config.min_context_slot)?;
                    let replacement_blockhash = config.replace_recent_blockhash.then(|| {
                        let (blockhash, last_valid_block_height) =
                            svm_reader.latest_blockhash_at(&config.commitment.unwrap_or_default());
                        tx.message.set_recent_blockhash(blockhash);
                        RpcBlockhash {
                            blockhash: blockhash.to_string(),
                            last_valid_block_height,
                        }
                    });
                    // Clone the message before moving the transaction for result formatting
                    let tx_message = tx.message.clone();
                    let before = transaction_pubkeys
                        .iter()
                        .map(|pubkey| {
                            svm_reader
                                .get_account(pubkey)
                                .map(|account| account.as_ref().map(SimulationAccountSnapshot::new))
                        })
                        .collect::<SurfpoolResult<Vec<_>>>()?;
                    let simulation = svm_reader.simulate_transaction(tx, config.sig_verify);
                    let balances = simulation_balances(
                        svm_reader,
                        &tx_message,
                        &transaction_pubkeys,
                        &before,
                        &simulation,
                    )?;
                    // The simulation writes nothing back, so this is also the post-simulation
                    // state of every requested account the transaction does not write.
                    let observed_state = observed_pubkeys
                        .iter()
                        .map(|pubkey| svm_reader.get_account(pubkey))
                        .collect::<SurfpoolResult<Vec<_>>>()?;
                    Ok::<_, jsonrpc_core::Error>((
                        read,
                        replacement_blockhash,
                        tx_message,
                        simulation,
                        balances,
                        observed_state,
                    ))
                })?;
            let loaded_accounts_data_size = match &simulation {
                Ok(info) => info.meta.loaded_accounts_data_size,
                Err(info) => info.meta.loaded_accounts_data_size,
            };
            let mut value = match simulation {
                Ok(tx_info) => {
                    let mut accounts = None;
                    if let Some(observed_accounts) = config.accounts {
                        let mut ui_accounts = vec![];
                        for (idx, observed_pubkey) in observed_accounts.addresses.iter().enumerate()
                        {
                            let mut ui_account = None;
                            for (updated_pubkey, account) in tx_info.post_accounts.iter() {
                                if observed_pubkey.eq(&updated_pubkey.to_string()) {
                                    ui_account = Some(
                                        svm_locker
                                            .account_to_rpc_keyed_account(
                                                updated_pubkey,
                                                account,
                                                &RpcAccountInfoConfig::default(),
                                                None,
                                            )
                                            .account,
                                    );
                                }
                            }
                            // post_accounts holds only the accounts the transaction writes.
                            if ui_account.is_none()
                                && let Some(account) = observed_state[idx].as_ref()
                            {
                                ui_account = Some(
                                    svm_locker
                                        .account_to_rpc_keyed_account(
                                            &observed_pubkeys[idx],
                                            account,
                                            &RpcAccountInfoConfig::default(),
                                            None,
                                        )
                                        .account,
                                );
                            }
                            ui_accounts.push(ui_account);
                        }
                        accounts = Some(ui_accounts);
                    }
                    get_simulate_transaction_result(
                        tx_info.meta,
                        accounts,
                        None,
                        replacement_blockhash,
                        config.inner_instructions,
                        &tx_message,
                        Some(&loaded_addresses_data),
                        Some(loaded_accounts_data_size),
                    )
                }
                // Like Agave, a failed simulation still returns one entry per requested
                // address, each `null`, instead of omitting `accounts`.
                Err(tx_info) => get_simulate_transaction_result(
                    tx_info.meta,
                    config
                        .accounts
                        .map(|observed_accounts| vec![None; observed_accounts.addresses.len()]),
                    Some(tx_info.err),
                    replacement_blockhash,
                    config.inner_instructions,
                    &tx_message,
                    Some(&loaded_addresses_data),
                    Some(loaded_accounts_data_size),
                ),
            };

            if let Some(balances) = balances {
                value.pre_balances = Some(balances.pre);
                value.post_balances = Some(balances.post);
                value.pre_token_balances = Some(balances.pre_tokens);
                value.post_token_balances = Some(balances.post_tokens);
            }

            Ok(read.respond(value))
        })
    }

    fn minimum_ledger_slot(&self, meta: Self::Metadata) -> BoxFuture<Result<Slot>> {
        let SurfnetRpcContext {
            svm_locker,
            remote_ctx,
        } = match meta.get_rpc_context(()) {
            Ok(res) => res,
            Err(e) => return e.into(),
        };

        Box::pin(async move {
            // Forward to remote if available, otherwise return genesis_slot for local chains
            // With sparse block storage, all slots from genesis_slot onwards are valid
            if let Some((remote_client, _)) = remote_ctx {
                remote_client
                    .client
                    .minimum_ledger_slot()
                    .await
                    .map_err(|e| SurfpoolError::client_error(e).into())
            } else {
                Ok(svm_locker.with_svm_reader(|svm| svm.genesis_slot))
            }
        })
    }

    fn get_block(
        &self,
        meta: Self::Metadata,
        slot: Slot,
        config: Option<RpcEncodingConfigWrapper<RpcBlockConfig>>,
    ) -> BoxFuture<Result<Option<UiConfirmedBlock>>> {
        let config = config.map(|c| c.convert_to_current()).unwrap_or_default();

        let SurfnetRpcContext {
            svm_locker,
            remote_ctx,
        } = match meta.get_rpc_context(config.commitment) {
            Ok(res) => res,
            Err(e) => return e.into(),
        };

        Box::pin(async move {
            let remote_client = remote_ctx.as_ref().map(|(client, _)| client.clone());
            let result = svm_locker.get_block(&remote_client, &slot, &config).await;
            Ok(result?.inner)
        })
    }

    fn get_block_time(
        &self,
        meta: Self::Metadata,
        slot: Slot,
    ) -> BoxFuture<Result<Option<UnixTimestamp>>> {
        let svm_locker = match meta.get_svm_locker() {
            Ok(locker) => locker,
            Err(e) => return e.into(),
        };

        Box::pin(async move {
            let block = svm_locker.with_svm_reader(|svm| svm.get_block_or_reconstruct(slot))?;
            Ok(block.map(|block| block.block_time))
        })
    }

    fn get_blocks(
        &self,
        meta: Self::Metadata,
        start_slot: Slot,
        wrapper: Option<RpcBlocksConfigWrapper>,
        config: Option<RpcContextConfig>,
    ) -> BoxFuture<Result<Vec<Slot>>> {
        let (end_slot, wrapper_config) = wrapper.map(|wrapper| wrapper.unzip()).unwrap_or_default();
        let config = config.or(wrapper_config).unwrap_or_default();
        // get blocks should default to processed rather than finalized to default to the most recent
        let commitment = config.commitment.unwrap_or(CommitmentConfig {
            commitment: CommitmentLevel::Processed,
        });

        const MAX_SLOT_RANGE: u64 = 500_000;
        if let Some(end) = end_slot
            && end < start_slot
        {
            // early return for invalid range
            return Box::pin(async { Ok(vec![]) });
        }

        let SurfnetRpcContext {
            svm_locker,
            remote_ctx,
        } = match meta.get_rpc_context(commitment) {
            Ok(res) => res,
            Err(e) => return e.into(),
        };

        Box::pin(async move {
            let committed_latest_slot = svm_locker
                .read_slot(Some(commitment), config.min_context_slot)?
                .slot();
            // As in Agave, a missing end slot means the largest range allowed, and
            // the range is checked after clamping it to the latest slot.
            let effective_end_slot = end_slot
                .unwrap_or_else(|| start_slot.saturating_add(MAX_SLOT_RANGE))
                .min(committed_latest_slot);

            if effective_end_slot.saturating_sub(start_slot) > MAX_SLOT_RANGE {
                return Err(Error::invalid_params(format!(
                    "Slot range too large. Maximum: {}, Requested: {}",
                    MAX_SLOT_RANGE,
                    effective_end_slot.saturating_sub(start_slot)
                )));
            }

            let genesis_slot = svm_locker.with_svm_reader(|svm| svm.genesis_slot);

            let (local_min_slot, local_slots, effective_end_slot) =
                if effective_end_slot < start_slot {
                    (None, vec![], effective_end_slot)
                } else {
                    // With sparse block storage, all slots from genesis_slot onwards are valid
                    // Return all slots in the requested range instead of filtering by stored blocks
                    let local_min_slot = Some(genesis_slot);
                    // A slot a time travel skipped holds no block.
                    let runs = svm_locker.with_svm_reader(|svm| {
                        svm.block_runs(start_slot.max(genesis_slot), effective_end_slot)
                    });
                    let local_slots: Vec<Slot> = runs.into_iter().flatten().collect();

                    (local_min_slot, local_slots, effective_end_slot)
                };

            let remote_slots = if let (Some((remote_client, _)), Some(local_min)) =
                (&remote_ctx, local_min_slot)
            {
                if start_slot < local_min {
                    let remote_end = effective_end_slot.min(local_min.saturating_sub(1));
                    if start_slot <= remote_end {
                        remote_client
                            .client
                            .get_blocks(start_slot, Some(remote_end))
                            .await
                            .unwrap_or_else(|_| vec![])
                    } else {
                        vec![]
                    }
                } else {
                    vec![]
                }
            } else if remote_ctx.is_some() && local_min_slot.is_none() {
                remote_ctx
                    .as_ref()
                    .unwrap()
                    .0
                    .client
                    .get_blocks(start_slot, Some(effective_end_slot))
                    .await
                    .unwrap_or_else(|_| vec![])
            } else {
                vec![]
            };

            // Combine results
            let mut combined_slots = remote_slots;
            combined_slots.extend(local_slots);
            combined_slots.sort_unstable();
            combined_slots.dedup();

            Ok(combined_slots)
        })
    }

    fn get_blocks_with_limit(
        &self,
        meta: Self::Metadata,
        start_slot: Slot,
        limit: usize,
        config: Option<RpcContextConfig>,
    ) -> BoxFuture<Result<Vec<Slot>>> {
        let config = config.unwrap_or_default();
        let commitment = config.commitment.unwrap_or(CommitmentConfig {
            commitment: CommitmentLevel::Processed,
        });

        if limit == 0 {
            return Box::pin(
                async move { Err(Error::invalid_params("Limit must be greater than 0")) },
            );
        }

        const MAX_LIMIT: usize = 500_000;
        if limit > MAX_LIMIT {
            return Box::pin(async move {
                Err(Error::invalid_params(format!(
                    "Limit too large. Maximum limit allowed: {}",
                    MAX_LIMIT
                )))
            });
        }

        let SurfnetRpcContext {
            svm_locker,
            remote_ctx,
        } = match meta.get_rpc_context(commitment) {
            Ok(res) => res,
            Err(e) => return e.into(),
        };

        Box::pin(async move {
            let committed_latest_slot = svm_locker
                .read_slot(Some(commitment), config.min_context_slot)?
                .slot();
            let genesis_slot = svm_locker.with_svm_reader(|svm| svm.genesis_slot);

            // With sparse block storage, all slots from genesis_slot onwards are valid
            // Return all slots in the requested range instead of filtering by stored blocks
            let local_min_slot = Some(genesis_slot);
            // A slot a time travel skipped holds no block.
            let runs = svm_locker.with_svm_reader(|svm| {
                svm.block_runs(start_slot.max(genesis_slot), committed_latest_slot)
            });
            let local_slots: Vec<Slot> = runs.into_iter().flatten().take(limit).collect();

            // fetch remote blocks when needed, using the same logic as get_blocks
            let remote_slots = if let (Some((remote_client, _)), Some(local_min)) =
                (&remote_ctx, local_min_slot)
            {
                if start_slot < local_min {
                    let remote_end = committed_latest_slot.min(local_min.saturating_sub(1));
                    if start_slot <= remote_end {
                        remote_client
                            .client
                            .get_blocks(start_slot, Some(remote_end))
                            .await
                            .unwrap_or_else(|_| vec![])
                    } else {
                        vec![]
                    }
                } else {
                    vec![]
                }
            } else if remote_ctx.is_some() && local_min_slot.is_none() {
                // no local blocks exist, fetch from remote
                remote_ctx
                    .as_ref()
                    .unwrap()
                    .0
                    .client
                    .get_blocks(start_slot, Some(committed_latest_slot))
                    .await
                    .unwrap_or_else(|_| vec![])
            } else {
                vec![]
            };

            let mut combined_slots = remote_slots;
            combined_slots.extend(local_slots);
            combined_slots.sort_unstable();
            combined_slots.dedup();

            // apply the limit take only the first 'limit' slots
            combined_slots.truncate(limit);

            Ok(combined_slots)
        })
    }

    fn get_transaction(
        &self,
        meta: Self::Metadata,
        signature_str: String,
        config: Option<RpcEncodingConfigWrapper<RpcTransactionConfig>>,
    ) -> BoxFuture<Result<Option<EncodedConfirmedTransactionWithStatusMeta>>> {
        let mut config = config.map(|c| c.convert_to_current()).unwrap_or_default();
        adjust_default_transaction_config(&mut config);

        Box::pin(async move {
            let signature = Signature::from_str(&signature_str)
                .map_err(|e| SurfpoolError::invalid_signature(&signature_str, e.to_string()))?;

            let SurfnetRpcContext {
                svm_locker,
                remote_ctx,
            } = meta.get_rpc_context(())?;

            // TODO: implement new interfaces in LiteSVM to get all the relevant info
            // needed to return the actual tx, not just some metadata
            match svm_locker
                .get_transaction(&remote_ctx.map(|(r, _)| r), &signature, config)
                .await?
            {
                GetTransactionResult::None(_) => Ok(None),
                GetTransactionResult::FoundTransaction(_, meta, _) => Ok(Some(meta)),
            }
        })
    }

    fn get_signatures_for_address(
        &self,
        meta: Self::Metadata,
        address: String,
        config: Option<RpcSignaturesForAddressConfig>,
    ) -> BoxFuture<Result<Vec<RpcConfirmedTransactionStatusWithSignature>>> {
        let RpcSignaturesForAddressConfig {
            before,
            until,
            limit,
            ..
        } = config.clone().unwrap_or_default();
        let pubkey =
            match verify_and_parse_signatures_for_address_params(address, before, until, limit) {
                Ok((pubkey, ..)) => pubkey,
                Err(e) => return Box::pin(async move { Err(e) }),
            };
        let SurfnetRpcContext {
            svm_locker,
            remote_ctx,
        } = match meta.get_rpc_context(()) {
            Ok(res) => res,
            Err(e) => return e.into(),
        };

        Box::pin(async move {
            let commitment = config.as_ref().and_then(|config| config.commitment);
            if !commitment.unwrap_or_default().is_at_least_confirmed() {
                return Err(Error::invalid_params(
                    "Method does not support commitment below `confirmed`",
                ));
            }
            svm_locker.read_slot(
                commitment,
                config.as_ref().and_then(|config| config.min_context_slot),
            )?;
            let signatures = svm_locker
                .get_signatures_for_address(&remote_ctx, &pubkey, config.as_ref())
                .await?
                .inner;
            Ok(signatures)
        })
    }

    fn get_transactions_for_address(
        &self,
        meta: Self::Metadata,
        address: String,
        config: Option<RpcGetTransactionsForAddressConfig>,
    ) -> BoxFuture<Result<RpcTransactionsForAddressResult>> {
        let pubkey = match verify_pubkey(&address) {
            Ok(s) => s,
            Err(e) => return e.into(),
        };
        let SurfnetRpcContext {
            svm_locker,
            remote_ctx,
        } = match meta.get_rpc_context(()) {
            Ok(res) => res,
            Err(e) => return e.into(),
        };
        let config = config.unwrap_or_default();

        Box::pin(async move {
            let result = svm_locker
                .get_transactions_for_address(&remote_ctx, &pubkey, &config)
                .await?
                .inner;
            Ok(result)
        })
    }

    fn get_first_available_block(&self, meta: Self::Metadata) -> BoxFuture<Result<Slot>> {
        let SurfnetRpcContext {
            svm_locker,
            remote_ctx,
        } = match meta.get_rpc_context(()) {
            Ok(res) => res,
            Err(e) => return e.into(),
        };

        Box::pin(async move {
            // `getBlock` serves every slot from the first local slot on, and forwards the ones
            // before it to the datasource, so on a fork the datasource's floor counts too, unless it
            // has since pruned past the fork.
            let first_local_slot = svm_locker.get_first_local_slot().unwrap_or_default();
            if let Some((remote_client, _)) = remote_ctx {
                remote_client
                    .client
                    .get_first_available_block()
                    .await
                    .map(|first| first.min(first_local_slot))
                    .map_err(|e| SurfpoolError::client_error(e).into())
            } else {
                Ok(first_local_slot)
            }
        })
    }

    fn get_latest_blockhash(
        &self,
        meta: Self::Metadata,
        config: Option<RpcContextConfig>,
    ) -> Result<RpcResponse<RpcBlockhash>> {
        let svm_locker = meta.get_svm_locker()?;

        let config = config.unwrap_or_default();
        let commitment = config.commitment.unwrap_or_default();

        svm_locker.with_svm_reader(|svm_reader| {
            let read = svm_reader.read_slot(Some(commitment), config.min_context_slot)?;
            let (blockhash, last_valid_block_height) = svm_reader.latest_blockhash_at(&commitment);
            Ok(read.respond(RpcBlockhash {
                blockhash: blockhash.to_string(),
                last_valid_block_height,
            }))
        })
    }

    fn is_blockhash_valid(
        &self,
        meta: Self::Metadata,
        blockhash: String,
        config: Option<RpcContextConfig>,
    ) -> Result<RpcResponse<bool>> {
        let hash = blockhash
            .parse::<solana_hash::Hash>()
            .map_err(|e| Error::invalid_params(format!("Invalid blockhash: {e:?}")))?;
        let config = config.unwrap_or_default();

        let svm_locker = meta.get_svm_locker()?;

        svm_locker.with_svm_reader(|svm_reader| {
            let read = svm_reader.read_slot(config.commitment, config.min_context_slot)?;
            // Agave checks the blockhash queue of the bank at the commitment.
            Ok(read.respond(
                svm_reader.check_blockhash_is_recent(&hash)
                    && svm_reader
                        .is_blockhash_visible_at(&hash, &config.commitment.unwrap_or_default()),
            ))
        })
    }

    fn get_fee_for_message(
        &self,
        meta: Self::Metadata,
        encoded: String,
        config: Option<RpcContextConfig>,
    ) -> BoxFuture<Result<RpcResponse<Option<u64>>>> {
        let message = match decode_and_deserialize::<VersionedMessage>(
            encoded,
            TransactionBinaryEncoding::Base64,
        ) {
            Ok((_, message)) => message,
            Err(e) => return Box::pin(async move { Err(e) }),
        };

        let config = config.unwrap_or_default();
        let SurfnetRpcContext {
            svm_locker,
            remote_ctx,
        } = match meta.get_rpc_context(config.commitment.unwrap_or_default()) {
            Ok(res) => res,
            Err(e) => return e.into(),
        };

        Box::pin(async move {
            let read = svm_locker.read_slot(config.commitment, config.min_context_slot)?;
            // As `sendTransaction` does, load a nonce account the surfnet hasn't fetched yet.
            if let Some(nonce) = SurfnetSvm::durable_nonce_address(&message) {
                svm_locker.get_account(&remote_ctx, &nonce, None).await?;
            }
            svm_locker.with_svm_reader(|svm_reader| {
                let fee = svm_reader.estimate_fee_for_message(&message)?;
                // As in Agave, a message has no fee unless the bank at the commitment holds its
                // blockhash or a durable nonce covers it.
                let has_lifetime = svm_reader.validate_message_blockhash(&message)
                    && svm_reader.is_blockhash_visible_at(
                        message.recent_blockhash(),
                        &config.commitment.unwrap_or_default(),
                    );
                Ok(read.respond(has_lifetime.then_some(fee)))
            })
        })
    }

    fn get_stake_minimum_delegation(
        &self,
        meta: Self::Metadata,
        config: Option<RpcContextConfig>,
    ) -> Result<RpcResponse<u64>> {
        let config = config.unwrap_or_default();
        let commitment_config = config.commitment.unwrap_or(CommitmentConfig {
            commitment: CommitmentLevel::Processed,
        });

        meta.get_svm_locker()?.with_svm_reader(|svm_reader| {
            let read = svm_reader.read_slot(Some(commitment_config), config.min_context_slot)?;
            Ok(read.respond(minimum_stake_delegation(&svm_reader.feature_set)))
        })
    }

    fn get_recent_prioritization_fees(
        &self,
        meta: Self::Metadata,
        pubkey_strs: Option<Vec<String>>,
    ) -> BoxFuture<Result<Vec<RpcPrioritizationFee>>> {
        if let Some(strs) = &pubkey_strs
            && let Err(e) = verify_input_count(strs.len(), MAX_PRIORITIZATION_FEE_ACCOUNTS)
        {
            return e.into();
        }
        let pubkeys_filter = match pubkey_strs
            .map(|strs| {
                strs.iter()
                    .map(|s| verify_pubkey(s))
                    .collect::<SurfpoolResult<Vec<_>>>()
            })
            .transpose()
        {
            Ok(pubkeys) => pubkeys,
            Err(e) => return e.into(),
        };

        let SurfnetRpcContext {
            svm_locker,
            remote_ctx,
        } = match meta.get_rpc_context(CommitmentConfig::confirmed()) {
            Ok(res) => res,
            Err(e) => return e.into(),
        };

        Box::pin(async move {
            let (blocks, transactions) = svm_locker.with_svm_reader(|svm_reader| {
                (svm_reader.blocks.clone(), svm_reader.transactions.clone())
            });

            // Get MAX_PRIORITIZATION_FEE_BLOCKS_CACHE most recent blocks
            let recent_headers = blocks
                .into_iter()?
                .sorted_by_key(|(slot, _)| std::cmp::Reverse(*slot))
                .take(MAX_PRIORITIZATION_FEE_BLOCKS_CACHE)
                .collect::<Vec<_>>();

            // Flatten the transactions map to get all transactions in the recent blocks
            let recent_transactions = recent_headers
                .into_iter()
                .flat_map(|(slot, header)| {
                    header
                        .signatures
                        .iter()
                        .filter_map(|signature| {
                            // Check if the signature exists in the transactions map
                            transactions
                                .get(&signature.to_string())
                                .ok()
                                .flatten()
                                .map(|tx| (slot, tx))
                        })
                        .collect::<Vec<_>>()
                })
                .collect::<Vec<_>>();

            // Helper function to extract compute unit price from a CompiledInstruction
            fn get_compute_unit_price(ix: CompiledInstruction, accounts: &[Pubkey]) -> Option<u64> {
                let program_account = accounts.get(ix.program_id_index as usize)?;
                if *program_account != compute_budget::id() {
                    return None;
                }

                if let Ok(ComputeBudgetInstruction::SetComputeUnitPrice(price)) =
                    borsh::from_slice::<ComputeBudgetInstruction>(&ix.data)
                {
                    return Some(price);
                }

                None
            }

            let mut prioritization_fees = BTreeMap::<Slot, (u64, HashMap<Pubkey, u64>)>::new();

            for (slot, tx) in recent_transactions {
                let SurfnetTransactionStatus::Processed(data) = tx else {
                    continue;
                };

                let (status_meta, _) = data.as_ref();
                let tx = &status_meta.transaction;

                // Program IDs cannot come from lookup tables, so static keys suffice
                // even when a transaction's lookup tables are no longer available.
                let static_account_keys = tx.message.static_account_keys();

                // Transactions without an explicit CU price contribute zero.
                let compute_unit_price = tx
                    .message
                    .instructions()
                    .iter()
                    .filter_map(|ix| get_compute_unit_price(ix.clone(), static_account_keys))
                    .next_back()
                    .unwrap_or(0);

                // Every processed transaction contributes to the slot minimum,
                // regardless of which accounts the caller requested.
                let (slot_minimum, account_minimums) = prioritization_fees
                    .entry(slot)
                    .or_insert_with(|| (compute_unit_price, HashMap::new()));

                *slot_minimum = (*slot_minimum).min(compute_unit_price);

                let Some(requested_accounts) = pubkeys_filter.as_ref() else {
                    continue;
                };

                let Ok(loaded_addresses) = svm_locker
                    .get_loaded_addresses(&remote_ctx, &tx.message)
                    .await
                else {
                    continue;
                };

                let account_keys = svm_locker.get_pubkeys_from_message(
                    &tx.message,
                    loaded_addresses.as_ref().map(|l| l.all_loaded_addresses()),
                );

                // Static accounts are followed by loaded writable addresses,
                // then loaded readonly addresses in v0 messages.
                let (static_count, loaded_writable_count) = match &tx.message {
                    VersionedMessage::Legacy(message) => (message.account_keys.len(), 0),
                    VersionedMessage::V0(message) => (
                        message.account_keys.len(),
                        message
                            .address_table_lookups
                            .iter()
                            .map(|lookup| lookup.writable_indexes.len())
                            .sum::<usize>(),
                    ),
                    VersionedMessage::V1(message) => (message.account_keys.len(), 0),
                };

                for (index, pubkey) in account_keys.iter().enumerate() {
                    if !requested_accounts.contains(pubkey) {
                        continue;
                    }

                    let is_writable = if index < static_count {
                        tx.message.is_maybe_writable_with_reserved_addresses(
                            index,
                            None::<&HashSet<Pubkey>>,
                        )
                    } else {
                        index < static_count + loaded_writable_count
                    };

                    if !is_writable {
                        continue;
                    }

                    account_minimums
                        .entry(*pubkey)
                        .and_modify(|fee| *fee = (*fee).min(compute_unit_price))
                        .or_insert(compute_unit_price);
                }
            }

            Ok(prioritization_fees
                .into_iter()
                .map(|(slot, (slot_minimum, account_minimums))| {
                    let mut fee = slot_minimum;

                    if let Some(requested_accounts) = pubkeys_filter.as_ref() {
                        for pubkey in requested_accounts {
                            if let Some(account_fee) = account_minimums.get(pubkey) {
                                fee = fee.max(*account_fee);
                            }
                        }
                    }

                    RpcPrioritizationFee {
                        slot,
                        prioritization_fee: fee,
                    }
                })
                .collect())
        })
    }
}

#[derive(Clone)]
struct SimulationAccountSnapshot {
    lamports: u64,
    owner: Pubkey,
    data: Vec<u8>,
}

impl SimulationAccountSnapshot {
    fn new(account: &impl ReadableAccount) -> Self {
        Self {
            lamports: account.lamports(),
            owner: *account.owner(),
            data: if is_token_program(account.owner()) {
                account.data().to_vec()
            } else {
                vec![]
            },
        }
    }
}

fn is_token_program(key: &Pubkey) -> bool {
    *key == spl_token_interface::id() || *key == spl_token_2022_interface::id()
}

struct SimulationBalances {
    pre: Vec<u64>,
    post: Vec<u64>,
    pre_tokens: Vec<UiTransactionTokenBalance>,
    post_tokens: Vec<UiTransactionTokenBalance>,
}

fn simulation_balances(
    svm: &SurfnetSvm,
    message: &VersionedMessage,
    pubkeys: &[Pubkey],
    before: &[Option<SimulationAccountSnapshot>],
    simulation: &std::result::Result<SimulatedTransactionInfo, FailedTransactionMetadata>,
) -> SurfpoolResult<Option<SimulationBalances>> {
    // solana-rpc 4.3.0 verifies signatures before entering bank simulation.
    if matches!(simulation, Err(info) if info.err == TransactionError::SignatureFailure) {
        return Ok(None);
    }

    let lamports = |accounts: &[Option<SimulationAccountSnapshot>]| {
        accounts
            .iter()
            .map(|account| account.as_ref().map_or(0, |account| account.lamports))
            .collect::<Vec<_>>()
    };
    let pre = lamports(before);
    let pre_tokens = simulation_token_balances(svm, message, pubkeys, before)?;
    let (post, post_tokens) = match simulation {
        Ok(info) => {
            let mut after = before.to_vec();
            for (pubkey, account) in &info.post_accounts {
                if let Some(index) = pubkeys.iter().position(|key| key == pubkey) {
                    after[index] = Some(SimulationAccountSnapshot::new(account));
                }
            }
            (
                lamports(&after),
                simulation_token_balances(svm, message, pubkeys, &after)?,
            )
        }
        Err(info) => {
            // Agave 4.3.2 transaction_processor::load_and_execute_sanitized_transactions
            // collects failed post-balances from rollback accounts, retaining only the fee debit.
            let mut post = pre.clone();
            if let Some(fee) = simulation_fee(&info.meta, Some(&info.err))
                && let Some(payer) = post.first_mut()
            {
                *payer -= fee;
            }
            (post, pre_tokens.clone())
        }
    };
    Ok(Some(SimulationBalances {
        pre,
        post,
        pre_tokens,
        post_tokens,
    }))
}

fn simulation_fee(metadata: &TransactionMetadata, error: Option<&TransactionError>) -> Option<u64> {
    // LiteSVM's check_and_process_transaction sets the signature only after payer validation.
    // Unsigned simulations can still have a default signature, so retain execution metadata
    // and loading errors as evidence. The calculated fee alone precedes payer validation.
    let charged = metadata.signature != Signature::default()
        || metadata.compute_units_consumed > 0
        || !metadata.logs.is_empty()
        || !metadata.inner_instructions.is_empty()
        || matches!(
            error,
            Some(
                TransactionError::ProgramAccountNotFound
                    | TransactionError::InvalidProgramForExecution
                    | TransactionError::MaxLoadedAccountsDataSizeExceeded
            )
        )
        || (matches!(error, Some(TransactionError::InstructionError(..))) && metadata.fee > 0);
    (error.is_none() || charged).then_some(metadata.fee)
}

fn simulation_token_balances(
    svm: &SurfnetSvm,
    message: &VersionedMessage,
    pubkeys: &[Pubkey],
    accounts: &[Option<SimulationAccountSnapshot>],
) -> SurfpoolResult<Vec<UiTransactionTokenBalance>> {
    // Match Agave's collector, including token program keys resolved through ALTs.
    if !pubkeys.iter().any(is_token_program) {
        return Ok(vec![]);
    }
    let mut balances = vec![];
    for (index, account) in accounts.iter().enumerate() {
        let Some(account) = account else { continue };
        if account.lamports == 0
            || message.is_invoked(index)
            || is_token_program(&pubkeys[index])
            || !is_token_program(&account.owner)
        {
            continue;
        }
        let Ok(account_index) = u8::try_from(index) else {
            continue;
        };
        let token_info = if account.owner == spl_token_interface::id() {
            spl_token_interface::state::Account::unpack(&account.data)
                .map(|token| (token.mint, token.owner, token.amount))
        } else {
            StateWithExtensions::<spl_token_2022_interface::state::Account>::unpack(&account.data)
                .map(|token| (token.base.mint, token.base.owner, token.base.amount))
        };
        let Ok((mint_key, owner, amount)) = token_info else {
            continue;
        };
        // A mint may itself be created by this simulation. Prefer this snapshot
        // over the live SVM, which deliberately contains none of its effects.
        let mint = match pubkeys.iter().position(|key| *key == mint_key) {
            Some(index) => accounts[index].clone(),
            None => svm
                .get_account(&mint_key)?
                .as_ref()
                .map(SimulationAccountSnapshot::new),
        };
        let Some(mint) = mint else { continue };
        if mint.lamports == 0 || mint.owner != account.owner {
            continue;
        }
        let decimals = if account.owner == spl_token_interface::id() {
            spl_token_interface::state::Mint::unpack(&mint.data).map(|mint| mint.decimals)
        } else {
            StateWithExtensions::<spl_token_2022_interface::state::Mint>::unpack(&mint.data)
                .map(|mint| mint.base.decimals)
        };
        let Ok(decimals) = decimals else {
            continue;
        };
        balances.push(
            TransactionTokenBalance {
                account_index,
                mint: mint_key.to_string(),
                ui_token_amount: token_amount_to_ui_amount_v3(
                    amount,
                    &SplTokenAdditionalDataV2::with_decimals(decimals),
                ),
                owner: owner.to_string(),
                program_id: account.owner.to_string(),
            }
            .into(),
        );
    }
    Ok(balances)
}

/// The minimum stake delegation, as Agave's `stake_utils::get_minimum_delegation`
/// reports it: one SOL once the v5 stake program is live, one lamport before it.
fn minimum_stake_delegation(feature_set: &FeatureSet) -> u64 {
    if feature_set.is_active(&upgrade_bpf_stake_program_to_v5::id()) {
        1_000_000_000
    } else {
        1
    }
}

fn get_simulate_transaction_result(
    metadata: TransactionMetadata,
    accounts: Option<Vec<Option<UiAccount>>>,
    error: Option<TransactionError>,
    replacement_blockhash: Option<RpcBlockhash>,
    include_inner_instructions: bool,
    message: &VersionedMessage,
    loaded_addresses: Option<&solana_message::v0::LoadedAddresses>,
    loaded_accounts_data_size: Option<u32>,
) -> RpcSimulateTransactionResult {
    RpcSimulateTransactionResult {
        accounts,
        fee: simulation_fee(&metadata, error.as_ref()),
        loaded_addresses: loaded_addresses.map(UiLoadedAddresses::from),
        err: error.map(|e| e.into()),
        inner_instructions: if include_inner_instructions {
            let account_keys = AccountKeys::new(message.static_account_keys(), loaded_addresses);
            Some(
                map_inner_instructions(metadata.inner_instructions.clone())
                    .map(|ix| parse_ui_inner_instructions(ix, &account_keys))
                    .collect(),
            )
        } else {
            None
        },
        logs: Some(metadata.logs.clone()),
        replacement_blockhash,
        return_data: if metadata.return_data.data.is_empty() {
            None
        } else {
            Some(metadata.return_data.clone().into())
        },
        units_consumed: Some(metadata.compute_units_consumed),
        loaded_accounts_data_size,
        pre_balances: None,
        post_balances: None,
        pre_token_balances: None,
        post_token_balances: None,
    }
}

#[cfg(test)]
mod tests {
    pub const LAMPORTS_PER_SOL: u64 = 1_000_000_000;

    use std::{
        sync::{Arc, Mutex},
        thread::JoinHandle,
    };

    use async_trait::async_trait;
    use base64::{Engine, prelude::BASE64_STANDARD};
    use bincode::Options;
    use crossbeam_channel::{Receiver, Sender};
    use solana_account::Account;
    use solana_account_decoder::{UiAccount, UiAccountData, UiAccountEncoding};
    use solana_address_lookup_table_interface::state::{AddressLookupTable, LookupTableMeta};
    use solana_client::{
        client_error::Result as ClientResult,
        nonblocking::rpc_client::RpcClient,
        rpc_client::RpcClientConfig,
        rpc_config::RpcSimulateTransactionAccountsConfig,
        rpc_request::RpcRequest,
        rpc_sender::{RpcSender, RpcTransportStats},
    };
    use solana_commitment_config::CommitmentConfig;
    use solana_hash::Hash;
    use solana_instruction::{AccountMeta, Instruction};
    use solana_keypair::Keypair;
    use solana_loader_v3_interface::state::UpgradeableLoaderState;
    use solana_message::{
        AddressLookupTableAccount, MessageHeader,
        legacy::Message as LegacyMessage,
        v0::Message as V0Message,
        v1::{MAX_TRANSACTION_SIZE, Message as V1Message, TransactionConfig},
    };
    use solana_program_pack::Pack;
    use solana_pubkey::Pubkey;
    use solana_sdk_ids::bpf_loader_upgradeable;
    use solana_signer::Signer;
    use solana_system_interface::{
        instruction::{self as system_instruction, transfer},
        program as system_program,
    };
    use solana_transaction::{
        Transaction,
        versioned::{Legacy, TransactionVersion, VersionedTransaction},
    };
    use solana_transaction_error::TransactionError;
    use solana_transaction_status::{
        EncodedTransaction, EncodedTransactionWithStatusMeta, TransactionDetails,
        UiCompiledInstruction, UiMessage, UiRawMessage, UiTransaction, UiTransactionEncoding,
        option_serializer::OptionSerializer,
    };
    use solana_transaction_status_client_types::UiTransactionConfig;
    use surfpool_types::{
        BlockProductionMode, ClockCommand, ClockEvent, SimnetCommand, SimnetConfig,
        TransactionConfirmationStatus,
    };
    use test_case::test_case;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    use super::*;
    use crate::{
        runloops::start_block_production_runloop,
        surfnet::{
            BlockHeader, INITIAL_SLOT, LEGACY_FINALIZATION_SLOT_THRESHOLD,
            remote::SurfnetRemoteClient, svm::MAX_RECENT_BLOCKHASHES_STANDARD,
        },
        tests::helpers::{TestSetup, UNSANITARY_TRANSACTION_ERROR, unsanitary_transactions},
        types::{SyntheticBlockhash, TokenAccount, TransactionWithStatusMeta},
    };

    fn new_airdrop_runloop(
        block_production_mode: BlockProductionMode,
    ) -> (
        TestSetup<SurfpoolFullRpc>,
        Sender<ClockEvent>,
        JoinHandle<std::result::Result<(), String>>,
    ) {
        let (commands_tx, commands_rx) = crossbeam_channel::unbounded();
        let setup = TestSetup::new_with_mempool(SurfpoolFullRpc, commands_tx.clone());
        let svm_locker = setup.context.svm_locker.clone();
        let (clock_events_tx, clock_events_rx) = crossbeam_channel::unbounded();
        let (clock_commands_tx, _clock_commands_rx) =
            crossbeam_channel::unbounded::<ClockCommand>();
        let simnet_config = SimnetConfig::default();
        let runloop = std::thread::spawn(move || {
            tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .enable_all()
                .build()
                .expect("airdrop runloop test runtime should start")
                .block_on(async {
                    start_block_production_runloop(
                        clock_events_rx,
                        clock_commands_tx,
                        commands_rx,
                        commands_tx,
                        svm_locker,
                        block_production_mode,
                        &None,
                        &simnet_config,
                        None,
                    )
                    .await
                    .map_err(|error| error.to_string())
                })
        });

        (setup, clock_events_tx, runloop)
    }

    fn stop_airdrop_runloop(
        setup: &TestSetup<SurfpoolFullRpc>,
        clock_events_tx: Sender<ClockEvent>,
        runloop: JoinHandle<std::result::Result<(), String>>,
    ) {
        let _ = setup
            .context
            .simnet_commands_tx
            .send(SimnetCommand::Terminate(None));
        drop(clock_events_tx);
        runloop
            .join()
            .expect("runloop thread should not panic")
            .expect("runloop should stop cleanly");
    }

    fn build_v1_transaction(
        payer: &Pubkey,
        signers: &[&Keypair],
        instructions: &[Instruction],
        recent_blockhash: &Hash,
    ) -> VersionedTransaction {
        let msg = VersionedMessage::V1(
            V1Message::try_compile_with_config(
                &payer,
                instructions,
                *recent_blockhash,
                TransactionConfig::empty()
                    .with_compute_unit_limit(20_000)
                    .with_loaded_accounts_data_size_limit(20_000),
            )
            .unwrap(),
        );
        VersionedTransaction::try_new(msg, signers).unwrap()
    }

    fn build_v0_transaction(
        payer: &Pubkey,
        signers: &[&Keypair],
        instructions: &[Instruction],
        recent_blockhash: &Hash,
    ) -> VersionedTransaction {
        let msg = VersionedMessage::V0(
            V0Message::try_compile(&payer, instructions, &[], *recent_blockhash).unwrap(),
        );
        VersionedTransaction::try_new(msg, signers).unwrap()
    }

    fn build_legacy_transaction(
        payer: &Pubkey,
        signers: &[&Keypair],
        instructions: &[Instruction],
        recent_blockhash: &Hash,
    ) -> VersionedTransaction {
        let msg = VersionedMessage::Legacy(LegacyMessage::new_with_blockhash(
            instructions,
            Some(payer),
            recent_blockhash,
        ));
        VersionedTransaction::try_new(msg, signers).unwrap()
    }

    #[test]
    fn simulate_transaction_omits_only_empty_return_data() {
        let mut metadata = TransactionMetadata::default();
        metadata.return_data.program_id = Pubkey::new_unique();
        let message = VersionedMessage::Legacy(LegacyMessage::default());

        let result = get_simulate_transaction_result(
            metadata, None, None, None, false, &message, None, None,
        );

        assert!(result.return_data.is_none());

        let mut metadata = TransactionMetadata::default();
        metadata.return_data.program_id = Pubkey::new_unique();
        metadata.return_data.data = vec![1];
        let result = get_simulate_transaction_result(
            metadata, None, None, None, false, &message, None, None,
        );

        assert!(result.return_data.is_some());
    }

    async fn send_and_await_transaction(
        tx: VersionedTransaction,
        setup: TestSetup<SurfpoolFullRpc>,
        mempool_rx: Receiver<SimnetCommand>,
    ) -> JoinHandle<String> {
        let setup_clone = setup.clone();
        let handle = hiro_system_kit::thread_named("send_tx")
            .spawn(move || {
                let res = hiro_system_kit::nestable_block_on(setup_clone.rpc.send_transaction(
                    Some(setup_clone.context),
                    bs58::encode(wincode::serialize(&tx).unwrap()).into_string(),
                    None,
                ))
                .unwrap();

                res
            })
            .unwrap();
        loop {
            match mempool_rx.recv() {
                Ok(SimnetCommand::ProcessTransaction(_, tx, status_tx, _, _)) => {
                    let tx = into_versioned_transaction(tx);
                    let sig = tx.signatures[0];
                    assert!(
                        setup.context.svm_locker.is_transaction_pending(&sig),
                        "sendTransaction should mark the signature before enqueueing it"
                    );
                    let mut writer = setup.context.svm_locker.0.write().await;
                    let slot = writer.get_latest_absolute_slot();
                    writer.transactions_queued_for_confirmation.push_back((
                        tx.clone(),
                        status_tx.clone(),
                        None,
                    ));
                    let tx_with_status_meta = TransactionWithStatusMeta {
                        slot,
                        transaction: tx,
                        ..Default::default()
                    };
                    let mutated_accounts = std::collections::HashSet::new();
                    writer
                        .transactions
                        .store(
                            sig.to_string(),
                            SurfnetTransactionStatus::processed(
                                tx_with_status_meta,
                                mutated_accounts,
                            ),
                        )
                        .unwrap();
                    status_tx
                        .send(TransactionStatusEvent::Success(
                            TransactionConfirmationStatus::Confirmed,
                        ))
                        .unwrap();
                    drop(writer);
                    setup.context.svm_locker.mark_transaction_complete(&sig);
                    assert!(!setup.context.svm_locker.is_transaction_pending(&sig));
                    break;
                }
                Ok(SimnetCommand::AirdropProcessed) => continue,
                _ => panic!("failed to receive transaction from mempool"),
            }
        }

        handle
    }

    #[test_case(None, false ; "when limit is None")]
    #[test_case(Some(1), false ; "when limit is ok")]
    #[test_case(Some(1000), true ; "when limit is above max spec")]
    fn test_get_recent_performance_samples(limit: Option<usize>, fails: bool) {
        let setup = TestSetup::new(SurfpoolFullRpc);
        let res = setup
            .rpc
            .get_recent_performance_samples(Some(setup.context), limit);

        if fails {
            assert!(res.is_err());
        } else {
            assert!(res.is_ok());
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_get_fee_for_message() {
        let setup = TestSetup::new(SurfpoolFullRpc);
        let runloop_context = setup.context;
        let rpc_server = setup.rpc;
        let payer = Keypair::new();
        let recipient = Pubkey::new_unique();
        let lamports_to_send = 5 * LAMPORTS_PER_SOL;
        let commitment_config_to_use = CommitmentConfig::confirmed();

        let wrong_comm_min_ctx_slot = runloop_context
            .svm_locker
            .get_slot_for_commitment(&commitment_config_to_use)
            + 10;

        let wrong_min_slot = runloop_context.svm_locker.get_latest_absolute_slot() + 10;
        let rpc_ctx_config_with_wrong_commitment = RpcContextConfig {
            commitment: Some(commitment_config_to_use),
            min_context_slot: Some(wrong_comm_min_ctx_slot),
        };
        let rpc_ctx_config_with_wrong_min_slot = RpcContextConfig {
            commitment: None,
            min_context_slot: Some(wrong_min_slot),
        };

        let instruction = transfer(&payer.pubkey(), &recipient, lamports_to_send);

        let latest_blockhash = runloop_context
            .svm_locker
            .with_svm_reader(|svm| svm.latest_blockhash());
        let message = solana_message::Message::new_with_blockhash(
            &[instruction],
            Some(&payer.pubkey()),
            &latest_blockhash,
        );
        let num_required_signatures = message.header.num_required_signatures as u64;
        let transaction =
            VersionedTransaction::try_new(VersionedMessage::Legacy(message), &[&payer]).unwrap();

        let message_bytes = bincode::options()
            .with_fixint_encoding()
            .serialize(&transaction.message)
            .expect("message serialization");
        let encoded_message = base64::engine::general_purpose::STANDARD.encode(&message_bytes);

        let get_fee_with_correct_config_pass_result = rpc_server
            .get_fee_for_message(Some(runloop_context.clone()), encoded_message.clone(), None)
            .await;

        assert!(
            get_fee_with_correct_config_pass_result.is_ok(),
            "Expected get_fee_for_message to pass with correct configs"
        );
        assert_eq!(
            get_fee_with_correct_config_pass_result
                .unwrap()
                .value
                .unwrap(),
            (num_required_signatures as u64) * 5_000,
            "Invalid return value"
        );

        let get_fee_with_wrong_commitment_fail_result = rpc_server
            .get_fee_for_message(
                Some(runloop_context.clone()),
                encoded_message.clone(),
                Some(rpc_ctx_config_with_wrong_commitment),
            )
            .await;

        let wrong_comm_expected_err: Result<()> = Result::Err(
            RpcCustomError::MinContextSlotNotReached {
                context_slot: wrong_comm_min_ctx_slot - 10,
            }
            .into(),
        );

        assert!(
            get_fee_with_wrong_commitment_fail_result.is_err(),
            "expected this txn to fail when min_ctx_slot > slot_for_commitment"
        );

        assert_eq!(
            get_fee_with_wrong_commitment_fail_result.err().unwrap(),
            wrong_comm_expected_err.err().unwrap()
        );

        let get_fee_with_wrong_mint_slot_fail_result = rpc_server
            .get_fee_for_message(
                Some(runloop_context.clone()),
                encoded_message,
                Some(rpc_ctx_config_with_wrong_min_slot),
            )
            .await;

        let wrong_min_slot_expected_err: Result<()> = Result::Err(
            RpcCustomError::MinContextSlotNotReached {
                context_slot: runloop_context
                    .svm_locker
                    .get_slot_for_commitment(&CommitmentConfig::finalized()),
            }
            .into(),
        );
        assert!(
            get_fee_with_wrong_mint_slot_fail_result.is_err(),
            "expected this txn to fail when min_ctx_slot > absolute_latest_slot"
        );
        assert_eq!(
            get_fee_with_wrong_mint_slot_fail_result.err().unwrap(),
            wrong_min_slot_expected_err.err().unwrap()
        );
    }

    async fn get_fee_for_message(
        setup: &TestSetup<SurfpoolFullRpc>,
        message: &VersionedMessage,
    ) -> u64 {
        fee_for_message(setup, message).await.expect("fee")
    }

    async fn fee_for_message(
        setup: &TestSetup<SurfpoolFullRpc>,
        message: &VersionedMessage,
    ) -> Option<u64> {
        let encoded =
            BASE64_STANDARD.encode(wincode::serialize(message).expect("message serialization"));

        setup
            .rpc
            .get_fee_for_message(Some(setup.context.clone()), encoded, None)
            .await
            .expect("get_fee_for_message")
            .value
    }

    /// 50_000 micro-lamports over a 300_000 CU limit is 15_000 lamports of prioritization fee.
    #[test_case(TransactionVersion::Legacy(Legacy::Legacy) ; "Legacy transactions")]
    #[test_case(TransactionVersion::Number(0) ; "V0 transactions")]
    #[tokio::test(flavor = "multi_thread")]
    async fn test_get_fee_for_message_includes_compute_budget_priority_fee(
        version: TransactionVersion,
    ) {
        let setup = TestSetup::new(SurfpoolFullRpc);
        let payer = Keypair::new();
        let recipient = Pubkey::new_unique();

        let instructions = [
            ComputeBudgetInstruction::set_compute_unit_limit(300_000),
            ComputeBudgetInstruction::set_compute_unit_price(50_000),
            transfer(&payer.pubkey(), &recipient, LAMPORTS_PER_SOL),
        ];
        let latest_blockhash = setup
            .context
            .svm_locker
            .with_svm_reader(|svm| svm.latest_blockhash());

        let transaction = match version {
            TransactionVersion::Number(0) => {
                build_v0_transaction(&payer.pubkey(), &[&payer], &instructions, &latest_blockhash)
            }
            _ => build_legacy_transaction(
                &payer.pubkey(),
                &[&payer],
                &instructions,
                &latest_blockhash,
            ),
        };

        assert_eq!(
            get_fee_for_message(&setup, &transaction.message).await,
            5_000 + 15_000
        );
    }

    /// A V0 message that loads accounts from a lookup table is priced without resolving it:
    /// v0 sanitization keeps program ids out of lookup tables.
    #[tokio::test(flavor = "multi_thread")]
    async fn test_get_fee_for_message_with_address_lookup_table() {
        let setup = TestSetup::new(SurfpoolFullRpc);
        let payer = Keypair::new();
        let recipient = Pubkey::new_unique();
        let lookup_table = AddressLookupTableAccount {
            key: Pubkey::new_unique(),
            addresses: vec![recipient],
        };

        let instructions = [
            ComputeBudgetInstruction::set_compute_unit_limit(300_000),
            ComputeBudgetInstruction::set_compute_unit_price(50_000),
            transfer(&payer.pubkey(), &recipient, LAMPORTS_PER_SOL),
        ];
        let latest_blockhash = setup
            .context
            .svm_locker
            .with_svm_reader(|svm| svm.latest_blockhash());

        let message = V0Message::try_compile(
            &payer.pubkey(),
            &instructions,
            &[lookup_table],
            latest_blockhash,
        )
        .unwrap();
        assert!(
            !message.address_table_lookups.is_empty(),
            "the message must use the lookup table for this test to mean anything"
        );

        assert_eq!(
            get_fee_for_message(&setup, &VersionedMessage::V0(message)).await,
            5_000 + 15_000
        );
    }

    /// V1 carries the prioritization fee in the message config, not ComputeBudget instructions.
    #[tokio::test(flavor = "multi_thread")]
    async fn test_get_fee_for_message_includes_v1_config_priority_fee() {
        let setup = TestSetup::new(SurfpoolFullRpc);
        let payer = Keypair::new();
        let recipient = Pubkey::new_unique();
        let instructions = [transfer(&payer.pubkey(), &recipient, LAMPORTS_PER_SOL)];
        let latest_blockhash = setup
            .context
            .svm_locker
            .with_svm_reader(|svm| svm.latest_blockhash());

        let build = |config: TransactionConfig| {
            VersionedMessage::V1(
                V1Message::try_compile_with_config(
                    &payer.pubkey(),
                    &instructions,
                    latest_blockhash,
                    config,
                )
                .unwrap(),
            )
        };

        let without_priority_fee =
            build(TransactionConfig::empty().with_compute_unit_limit(20_000));
        let with_priority_fee = build(
            TransactionConfig::empty()
                .with_compute_unit_limit(20_000)
                .with_priority_fee(25_000),
        );

        assert_eq!(
            get_fee_for_message(&setup, &without_priority_fee).await,
            5_000
        );
        assert_eq!(
            get_fee_for_message(&setup, &with_priority_fee).await,
            5_000 + 25_000
        );
    }

    /// As in Agave, a message whose blockhash has expired has no fee, unless the surfnet skips
    /// blockhash checks.
    #[tokio::test(flavor = "multi_thread")]
    async fn test_get_fee_for_message_is_null_for_an_expired_blockhash() {
        let setup = TestSetup::new(SurfpoolFullRpc);
        let payer = Keypair::new();
        let message = VersionedMessage::Legacy(LegacyMessage::new_with_blockhash(
            &[transfer(
                &payer.pubkey(),
                &Pubkey::new_unique(),
                LAMPORTS_PER_SOL,
            )],
            Some(&payer.pubkey()),
            &Hash::new_unique(),
        ));

        assert_eq!(fee_for_message(&setup, &message).await, None);

        setup
            .context
            .svm_locker
            .with_svm_writer(|svm| svm.skip_blockhash_check = true);
        assert_eq!(fee_for_message(&setup, &message).await, Some(5_000));
    }

    /// A durable nonce message keeps its fee once its blockhash is no longer recent.
    #[tokio::test(flavor = "multi_thread")]
    async fn test_get_fee_for_message_prices_a_durable_nonce_message() {
        use solana_nonce::{
            state::{Data, DurableNonce, State},
            versions::Versions,
        };

        let setup = TestSetup::new(SurfpoolFullRpc);
        let (payer, nonce) = (Keypair::new(), Pubkey::new_unique());
        let stored = DurableNonce::from_blockhash(&Hash::new_unique());
        let state = State::Initialized(Data::new(payer.pubkey(), stored, 5_000));
        setup.context.svm_locker.with_svm_writer(|svm| {
            svm.set_account(
                &nonce,
                Account {
                    lamports: LAMPORTS_PER_SOL,
                    data: bincode::serialize(&Versions::new(state)).unwrap(),
                    owner: system_program::id(),
                    executable: false,
                    rent_epoch: 0,
                },
            )
            .unwrap()
        });
        let message = VersionedMessage::Legacy(LegacyMessage::new_with_blockhash(
            &[
                system_instruction::advance_nonce_account(&nonce, &payer.pubkey()),
                transfer(&payer.pubkey(), &Pubkey::new_unique(), LAMPORTS_PER_SOL),
            ],
            Some(&payer.pubkey()),
            stored.as_hash(),
        ));

        assert_eq!(fee_for_message(&setup, &message).await, Some(5_000));
    }

    /// As `sendTransaction` does, the fee lookup loads a nonce account the surfnet hasn't fetched
    /// from its datasource yet.
    #[tokio::test(flavor = "multi_thread")]
    async fn test_get_fee_for_message_fetches_an_unfetched_nonce_account() {
        use solana_nonce::{
            state::{Data, DurableNonce, State},
            versions::Versions,
        };

        let (payer, nonce) = (Keypair::new(), Pubkey::new_unique());
        let stored = DurableNonce::from_blockhash(&Hash::new_unique());
        let state = State::Initialized(Data::new(payer.pubkey(), stored, 5_000));
        let data = bincode::serialize(&Versions::new(state)).unwrap();

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("test datasource should bind");
        let address = listener
            .local_addr()
            .expect("test datasource should have an address");
        let datasource_request = tokio::spawn(async move {
            let (mut stream, _) = listener
                .accept()
                .await
                .expect("the fee lookup should reach the datasource");
            let mut request = [0; 4096];
            let bytes_read = stream
                .read(&mut request)
                .await
                .expect("test datasource should read the request");
            let request = String::from_utf8_lossy(&request[..bytes_read]);
            assert!(request.contains("getAccountInfo") && request.contains(&nonce.to_string()));

            let body = serde_json::json!({
                "jsonrpc": "2.0",
                "id": 0,
                "result": {
                    "context": { "slot": 1 },
                    "value": {
                        "data": [BASE64_STANDARD.encode(&data), "base64"],
                        "executable": false,
                        "lamports": LAMPORTS_PER_SOL,
                        "owner": system_program::id().to_string(),
                        "rentEpoch": 0,
                        "space": data.len(),
                    },
                },
            })
            .to_string();
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}",
                body.len(),
                body
            );
            stream
                .write_all(response.as_bytes())
                .await
                .expect("test datasource should write the response");
        });

        let mut setup = TestSetup::new(SurfpoolFullRpc);
        setup.context.remote_rpc_client =
            Some(SurfnetRemoteClient::new(format!("http://{address}")));
        let message = VersionedMessage::Legacy(LegacyMessage::new_with_blockhash(
            &[
                system_instruction::advance_nonce_account(&nonce, &payer.pubkey()),
                transfer(&payer.pubkey(), &Pubkey::new_unique(), LAMPORTS_PER_SOL),
            ],
            Some(&payer.pubkey()),
            stored.as_hash(),
        ));

        assert_eq!(fee_for_message(&setup, &message).await, Some(5_000));
        datasource_request
            .await
            .expect("the datasource should have answered");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_get_signatures_for_address_rejects_invalid_params() {
        let setup = TestSetup::new(SurfpoolFullRpc);
        let bad = || Some("not-a-signature".to_string());

        for config in [
            RpcSignaturesForAddressConfig {
                limit: Some(0),
                ..Default::default()
            },
            RpcSignaturesForAddressConfig {
                limit: Some(1001),
                ..Default::default()
            },
            RpcSignaturesForAddressConfig {
                before: bad(),
                ..Default::default()
            },
            RpcSignaturesForAddressConfig {
                until: bad(),
                ..Default::default()
            },
        ] {
            let err = setup
                .rpc
                .get_signatures_for_address(
                    Some(setup.context.clone()),
                    Pubkey::new_unique().to_string(),
                    Some(config.clone()),
                )
                .await
                .expect_err(&format!("{config:?} should be rejected"));
            assert_eq!(err.code, jsonrpc_core::ErrorCode::InvalidParams);
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_get_signature_statuses() {
        let pks = (0..10).map(|_| Pubkey::new_unique());
        let valid_txs = pks.len();
        let invalid_txs = pks.len();
        let payer = Keypair::new();
        let mut setup = TestSetup::new(SurfpoolFullRpc).without_blockhash().await;
        let recent_blockhash = setup
            .context
            .svm_locker
            .with_svm_reader(|svm_reader| svm_reader.latest_blockhash());

        let valid = pks
            .clone()
            .map(|pk| {
                Transaction::new_signed_with_payer(
                    &[system_instruction::transfer(
                        &payer.pubkey(),
                        &pk,
                        LAMPORTS_PER_SOL,
                    )],
                    Some(&payer.pubkey()),
                    &[payer.insecure_clone()],
                    recent_blockhash,
                )
            })
            .collect::<Vec<_>>();
        let invalid = pks
            .map(|pk| {
                Transaction::new_unsigned(LegacyMessage::new(
                    &[system_instruction::transfer(
                        &pk,
                        &payer.pubkey(),
                        LAMPORTS_PER_SOL,
                    )],
                    Some(&payer.pubkey()),
                ))
            })
            .collect::<Vec<_>>();
        let txs = valid
            .into_iter()
            .chain(invalid.into_iter())
            .map(|tx| VersionedTransaction {
                signatures: tx.signatures,
                message: VersionedMessage::Legacy(tx.message),
            })
            .collect::<Vec<_>>();
        let _ = setup.context.svm_locker.0.write().await.airdrop(
            &payer.pubkey(),
            (valid_txs + invalid_txs) as u64 * 2 * LAMPORTS_PER_SOL,
        );
        setup.process_txs(txs.clone()).await;

        // Capture the expected slot before the call to verify context slot consistency
        let current_slot = setup
            .context
            .svm_locker
            .with_svm_reader(|svm_reader| svm_reader.get_latest_absolute_slot());

        // fetch while transactions are still in processed status
        {
            let res = setup
                .rpc
                .get_signature_statuses(
                    Some(setup.context.clone()),
                    txs.iter().map(|tx| tx.signatures[0].to_string()).collect(),
                    None,
                )
                .await
                .unwrap();
            assert_eq!(
                res.value.iter().flatten().collect::<Vec<_>>().len(),
                0,
                "processed transactions should not be returning values"
            );
        }

        // confirm a block to move transactions to confirmed status
        setup
            .context
            .svm_locker
            .confirm_current_block(&None)
            .await
            .unwrap();
        let res = setup
            .rpc
            .get_signature_statuses(
                Some(setup.context),
                txs.iter().map(|tx| tx.signatures[0].to_string()).collect(),
                None,
            )
            .await
            .unwrap();

        // Verify context slot is captured at the beginning of the call
        assert_eq!(
            res.context.slot,
            current_slot + 1,
            "Context slot should be captured at the beginning of the call, not after lookups"
        );

        assert_eq!(
            res.value
                .iter()
                .filter(|status| {
                    println!("status: {:?}", status);
                    if let Some(s) = status {
                        s.status.is_ok()
                    } else {
                        false
                    }
                })
                .count(),
            valid_txs,
            "incorrect number of valid txs"
        );
        assert_eq!(
            res.value
                .iter()
                .filter(|status| if let Some(s) = status {
                    s.status.is_err()
                } else {
                    true
                })
                .count(),
            invalid_txs,
            "incorrect number of invalid txs"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_get_signature_statuses_respects_search_transaction_history() {
        let missing_signature = Signature::new_unique();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("test datasource should bind");
        let address = listener
            .local_addr()
            .expect("test datasource should have an address");
        let datasource_request = tokio::spawn(async move {
            let (mut stream, _) = listener
                .accept()
                .await
                .expect("history lookup should reach the datasource");
            let mut request = [0; 4096];
            let bytes_read = stream
                .read(&mut request)
                .await
                .expect("test datasource should read the request");
            let request = String::from_utf8_lossy(&request[..bytes_read]);
            assert!(request.contains("getTransaction"));

            let body = r#"{"jsonrpc":"2.0","result":null,"id":0}"#;
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}",
                body.len(),
                body
            );
            stream
                .write_all(response.as_bytes())
                .await
                .expect("test datasource should write the response");
        });

        let mut setup = TestSetup::new(SurfpoolFullRpc);
        setup.context.remote_rpc_client =
            Some(SurfnetRemoteClient::new(format!("http://{address}")));

        for config in [
            None,
            Some(RpcSignatureStatusConfig {
                search_transaction_history: false,
            }),
        ] {
            let response = setup
                .rpc
                .get_signature_statuses(
                    Some(setup.context.clone()),
                    vec![missing_signature.to_string()],
                    config,
                )
                .await
                .expect("recent-status lookups must not query the datasource");

            assert_eq!(response.value.len(), 1);
            assert!(response.value[0].is_none());
        }

        setup
            .context
            .svm_locker
            .mark_transaction_pending(missing_signature);
        setup
            .context
            .svm_locker
            .mark_transaction_pending(missing_signature);

        for _ in 0..2 {
            let response = setup
                .rpc
                .get_signature_statuses(
                    Some(setup.context.clone()),
                    vec![missing_signature.to_string()],
                    Some(RpcSignatureStatusConfig {
                        search_transaction_history: true,
                    }),
                )
                .await
                .expect("pending local transactions must not query the datasource");

            assert_eq!(response.value.len(), 1);
            assert!(response.value[0].is_none());
            setup
                .context
                .svm_locker
                .mark_transaction_complete(&missing_signature);
        }

        let result = setup
            .rpc
            .get_signature_statuses(
                Some(setup.context),
                vec![missing_signature.to_string()],
                Some(RpcSignatureStatusConfig {
                    search_transaction_history: true,
                }),
            )
            .await
            .expect("history lookup should accept a missing upstream transaction");

        assert_eq!(result.value.len(), 1);
        assert!(result.value[0].is_none());
        datasource_request
            .await
            .expect("test datasource should receive the history lookup");
    }

    #[test]
    fn test_send_transaction_clears_pending_signature_when_enqueue_fails() {
        let (mempool_tx, mempool_rx) = crossbeam_channel::unbounded();
        drop(mempool_rx);
        let setup = TestSetup::new_with_mempool(SurfpoolFullRpc, mempool_tx);
        let payer = Keypair::new();
        let recent_blockhash = setup
            .context
            .svm_locker
            .with_svm_reader(|svm_reader| svm_reader.latest_blockhash());
        let transaction =
            build_legacy_transaction(&payer.pubkey(), &[&payer], &[], &recent_blockhash);
        let signature = transaction.signatures[0];

        let result = hiro_system_kit::nestable_block_on(setup.rpc.send_transaction(
            Some(setup.context.clone()),
            bs58::encode(bincode::serialize(&transaction).unwrap()).into_string(),
            None,
        ));

        assert!(result.is_err());
        assert!(!setup.context.svm_locker.is_transaction_pending(&signature));
    }

    #[test]
    fn a_malformed_transaction_does_not_stop_block_production() {
        let (setup, clock_events_tx, runloop) =
            new_airdrop_runloop(BlockProductionMode::Transaction);
        let payer = Keypair::new();
        setup.context.svm_locker.with_svm_writer(|svm| {
            svm.airdrop(&payer.pubkey(), LAMPORTS_PER_SOL)
                .expect("payer airdrop should be accepted")
                .expect("payer airdrop transaction should succeed");
        });
        let recent_blockhash = setup
            .context
            .svm_locker
            .with_svm_reader(|svm| svm.latest_blockhash());
        let send = |transaction: &VersionedTransaction| {
            hiro_system_kit::nestable_block_on(setup.rpc.send_transaction(
                Some(setup.context.clone()),
                bs58::encode(bincode::serialize(transaction).unwrap()).into_string(),
                Some(SurfpoolRpcSendTransactionConfig {
                    base: RpcSendTransactionConfig {
                        skip_preflight: true,
                        ..RpcSendTransactionConfig::default()
                    },
                    skip_sig_verify: None,
                }),
            ))
        };

        for transaction in unsanitary_transactions(&payer, recent_blockhash) {
            let error = send(&transaction).expect_err("an unsanitary transaction must be refused");
            assert_eq!(error.code, jsonrpc_core::ErrorCode::InvalidParams);
            assert_eq!(error.message, UNSANITARY_TRANSACTION_ERROR);
        }
        let landed = send(&build_legacy_transaction(
            &payer.pubkey(),
            &[&payer],
            &[transfer(&payer.pubkey(), &Pubkey::new_unique(), 1_000_000)],
            &recent_blockhash,
        ));

        stop_airdrop_runloop(&setup, clock_events_tx, runloop);
        assert!(
            landed.is_ok(),
            "the runloop should still process transactions, got {landed:?}"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn simulate_transaction_refuses_an_unsanitary_transaction_as_agave_does() {
        let setup = TestSetup::new(SurfpoolFullRpc);
        let recent_blockhash = setup
            .context
            .svm_locker
            .with_svm_reader(|svm| svm.latest_blockhash());

        for transaction in unsanitary_transactions(&Keypair::new(), recent_blockhash) {
            let error = setup
                .rpc
                .simulate_transaction(
                    Some(setup.context.clone()),
                    bs58::encode(bincode::serialize(&transaction).unwrap()).into_string(),
                    None,
                )
                .await
                .expect_err("an unsanitary transaction must be refused");
            assert_eq!(error.code, jsonrpc_core::ErrorCode::InvalidParams);
            assert_eq!(error.message, UNSANITARY_TRANSACTION_ERROR);
        }
    }

    #[test]
    fn test_request_airdrop() {
        let pk = Pubkey::new_unique();
        let lamports = 1_000_000;
        let setup = TestSetup::new_with_serial_vm_executor(SurfpoolFullRpc);
        let res = setup
            .rpc
            .request_airdrop(Some(setup.context.clone()), pk.to_string(), lamports, None)
            .unwrap();
        let sig = Signature::from_str(res.as_str()).unwrap();
        let state_reader = setup.context.svm_locker.0.blocking_read();
        assert_eq!(
            state_reader
                .inner
                .get_account(&pk)
                .unwrap()
                .unwrap()
                .lamports,
            lamports,
            "airdropped amount is incorrect"
        );
        assert!(
            state_reader.get_transaction(&sig).unwrap().is_some(),
            "transaction is not found in the SVM"
        );
        assert!(
            state_reader
                .transactions
                .get(&sig.to_string())
                .unwrap()
                .is_some(),
            "transaction is not found in the history"
        );
    }

    #[test]
    fn request_airdrop_produces_blocks_only_in_transaction_mode() {
        let (transaction_setup, transaction_clock_tx, transaction_runloop) =
            new_airdrop_runloop(BlockProductionMode::Transaction);
        let transaction_start_slot = transaction_setup
            .context
            .svm_locker
            .0
            .blocking_read()
            .latest_epoch_info
            .absolute_slot;
        let airdrop_signature = transaction_setup
            .rpc
            .request_airdrop(
                Some(transaction_setup.context.clone()),
                Pubkey::new_unique().to_string(),
                LAMPORTS_PER_SOL,
                None,
            )
            .expect("successful requestAirdrop should succeed");
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        let finalized = loop {
            if !transaction_setup
                .context
                .svm_locker
                .has_transactions_pending_finalization()
            {
                break true;
            }
            if transaction_runloop.is_finished() || std::time::Instant::now() >= deadline {
                break false;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        };
        stop_airdrop_runloop(
            &transaction_setup,
            transaction_clock_tx,
            transaction_runloop,
        );
        assert!(
            finalized,
            "a successful airdrop should finalize in transaction mode"
        );
        let airdrop_block = transaction_setup
            .context
            .svm_locker
            .0
            .blocking_read()
            .blocks
            .get(&transaction_start_slot)
            .unwrap()
            .expect("the airdrop should be confirmed in the first produced block");
        assert_eq!(
            airdrop_block.signatures,
            vec![Signature::from_str(&airdrop_signature).unwrap()],
            "the first produced block should contain only the airdrop"
        );
        assert_eq!(
            transaction_setup
                .context
                .svm_locker
                .0
                .blocking_read()
                .latest_epoch_info
                .absolute_slot,
            transaction_start_slot
                + transaction_setup
                    .context
                    .svm_locker
                    .with_svm_reader(|svm| svm.finalization_slot_threshold()),
            "a successful airdrop should produce blocks through finalization in transaction mode"
        );

        let (rejected_setup, rejected_clock_tx, rejected_runloop) =
            new_airdrop_runloop(BlockProductionMode::Transaction);
        let rejected_start_slot = rejected_setup
            .context
            .svm_locker
            .0
            .blocking_read()
            .latest_epoch_info
            .absolute_slot;
        let rejected = rejected_setup
            .rpc
            .request_airdrop(
                Some(rejected_setup.context.clone()),
                Pubkey::new_unique().to_string(),
                0,
                None,
            )
            .expect_err("rejected requestAirdrop should return an RPC error");
        assert_eq!(rejected.code, jsonrpc_core::ErrorCode::InvalidParams);
        stop_airdrop_runloop(&rejected_setup, rejected_clock_tx, rejected_runloop);
        assert_eq!(
            rejected_setup
                .context
                .svm_locker
                .0
                .blocking_read()
                .latest_epoch_info
                .absolute_slot,
            rejected_start_slot,
            "a rejected airdrop should not confirm a block"
        );

        let (manual_setup, manual_clock_tx, manual_runloop) =
            new_airdrop_runloop(BlockProductionMode::Manual);
        let manual_start_slot = manual_setup
            .context
            .svm_locker
            .0
            .blocking_read()
            .latest_epoch_info
            .absolute_slot;
        manual_setup
            .rpc
            .request_airdrop(
                Some(manual_setup.context.clone()),
                Pubkey::new_unique().to_string(),
                LAMPORTS_PER_SOL,
                None,
            )
            .expect("successful manual-mode requestAirdrop should succeed");
        stop_airdrop_runloop(&manual_setup, manual_clock_tx, manual_runloop);
        assert_eq!(
            manual_setup
                .context
                .svm_locker
                .0
                .blocking_read()
                .latest_epoch_info
                .absolute_slot,
            manual_start_slot,
            "a successful airdrop should not confirm a block in manual mode"
        );
    }

    #[test_case(TransactionVersion::Legacy(Legacy::Legacy) ; "Legacy transactions")]
    #[test_case(TransactionVersion::Number(0) ; "V0 transactions")]
    #[test_case(TransactionVersion::Number(1) ; "V1 transactions")]
    #[tokio::test(flavor = "multi_thread")]
    async fn test_send_transaction(version: TransactionVersion) {
        let payer = Keypair::new();
        let pk = Pubkey::new_unique();
        let (mempool_tx, mempool_rx) = crossbeam_channel::unbounded();
        let setup = TestSetup::new_with_mempool(SurfpoolFullRpc, mempool_tx);
        let recent_blockhash = setup
            .context
            .svm_locker
            .with_svm_reader(|svm_reader| svm_reader.latest_blockhash());

        let tx = match version {
            TransactionVersion::Legacy(_) => build_legacy_transaction(
                &payer.pubkey(),
                &[&payer.insecure_clone()],
                &[system_instruction::transfer(
                    &payer.pubkey(),
                    &pk,
                    LAMPORTS_PER_SOL,
                )],
                &recent_blockhash,
            ),
            TransactionVersion::Number(0) => build_v0_transaction(
                &payer.pubkey(),
                &[&payer.insecure_clone()],
                &[system_instruction::transfer(
                    &payer.pubkey(),
                    &pk,
                    LAMPORTS_PER_SOL,
                )],
                &recent_blockhash,
            ),
            TransactionVersion::Number(1) => build_v1_transaction(
                &payer.pubkey(),
                &[&payer.insecure_clone()],
                &[system_instruction::transfer(
                    &payer.pubkey(),
                    &pk,
                    LAMPORTS_PER_SOL,
                )],
                &recent_blockhash,
            ),
            _ => unimplemented!(),
        };

        let _ = setup
            .context
            .svm_locker
            .0
            .write()
            .await
            .airdrop(&payer.pubkey(), 2 * LAMPORTS_PER_SOL);

        let handle = send_and_await_transaction(tx.clone(), setup.clone(), mempool_rx).await;
        assert_eq!(
            handle.join().unwrap(),
            tx.signatures[0].to_string(),
            "incorrect signature"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_simulation_metadata_preflight_does_not_invent_empty_loaded_addresses() {
        for invalid_signature in [false, true] {
            let (setup, mempool_rx) =
                TestSetup::new_with_serial_vm_executor_and_mempool(SurfpoolFullRpc);
            let payer = Keypair::new();
            let recipient = Pubkey::new_unique();
            let table = Pubkey::new_unique();
            let locker = setup.context.svm_locker.clone();
            locker.with_svm_writer(|svm| {
                for key in [payer.pubkey(), recipient] {
                    svm.set_account(
                        &key,
                        Account {
                            lamports: LAMPORTS_PER_SOL,
                            owner: system_program::id(),
                            ..Account::default()
                        },
                    )
                    .unwrap();
                }
                svm.set_account(
                    &table,
                    Account {
                        lamports: LAMPORTS_PER_SOL,
                        owner: solana_address_lookup_table_interface::program::id(),
                        data: AddressLookupTable {
                            meta: LookupTableMeta::default(),
                            addresses: vec![recipient].into(),
                        }
                        .serialize_for_tests()
                        .unwrap(),
                        ..Account::default()
                    },
                )
                .unwrap();
            });
            let blockhash = locker.with_svm_reader(|svm| svm.latest_blockhash());
            let message = V0Message::try_compile(
                &payer.pubkey(),
                &[system_instruction::transfer(
                    &payer.pubkey(),
                    &recipient,
                    2 * LAMPORTS_PER_SOL,
                )],
                &[AddressLookupTableAccount {
                    key: table,
                    addresses: vec![recipient],
                }],
                blockhash,
            )
            .unwrap();
            assert_eq!(message.address_table_lookups.len(), 1);
            let mut tx =
                VersionedTransaction::try_new(VersionedMessage::V0(message), &[&payer]).unwrap();
            if invalid_signature {
                tx.signatures[0] = Signature::default();
            }
            let processor = (!invalid_signature).then(|| {
                std::thread::spawn(move || {
                    let SimnetCommand::ProcessTransaction(_, tx, status_tx, skip_preflight, _) =
                        mempool_rx
                            .recv_timeout(std::time::Duration::from_secs(5))
                            .unwrap()
                    else {
                        panic!("expected a transaction");
                    };
                    hiro_system_kit::nestable_block_on(locker.process_transaction(
                        &None,
                        into_versioned_transaction(tx),
                        status_tx,
                        skip_preflight,
                        true,
                    ))
                    .unwrap();
                })
            });
            let error = setup
                .rpc
                .send_transaction(
                    Some(setup.context),
                    bs58::encode(wincode::serialize(&tx).unwrap()).into_string(),
                    None,
                )
                .await
                .unwrap_err();
            if let Some(processor) = processor {
                processor.join().unwrap();
            }
            assert_eq!(error.code, jsonrpc_core::ErrorCode::ServerError(-32002));
            let data = error
                .data
                .as_ref()
                .unwrap_or_else(|| panic!("missing preflight data: {error:?}"));
            assert_eq!(data.get("loadedAddresses"), Some(&serde_json::Value::Null));
            for field in [
                "preBalances",
                "postBalances",
                "preTokenBalances",
                "postTokenBalances",
            ] {
                assert_eq!(data[field], serde_json::Value::Null, "{field}");
            }
            if invalid_signature {
                assert_eq!(data["err"], "SignatureFailure");
                assert_eq!(data["fee"], serde_json::Value::Null);
            } else {
                assert!(data["err"]["InstructionError"].is_array());
                assert_eq!(data["fee"], 5_000);
            }
        }
    }

    #[test]
    fn test_simulation_metadata_rejects_token_2022_layout_owned_by_legacy_token() {
        use spl_token_2022_interface::extension::AccountType;

        let setup = TestSetup::new(SurfpoolFullRpc);
        let mint = Pubkey::new_unique();
        let owner = Pubkey::new_unique();
        let token_program = spl_token_interface::id();
        let pubkeys = [Pubkey::new_unique(), mint, token_program];
        let message = VersionedMessage::Legacy(LegacyMessage::new(&[], None));
        let mut mint_data = vec![0; spl_token_interface::state::Mint::LEN];
        spl_token_interface::state::Mint {
            decimals: 6,
            is_initialized: true,
            ..Default::default()
        }
        .pack_into_slice(&mut mint_data);
        let token = TokenAccount::new(&token_program, owner, mint, None);
        let account = |data| {
            Some(SimulationAccountSnapshot::new(&Account {
                lamports: LAMPORTS_PER_SOL,
                owner: token_program,
                data,
                ..Account::default()
            }))
        };
        let accounts = [account(token.pack_into_vec()), account(mint_data), None];
        setup.context.svm_locker.with_svm_reader(|svm| {
            assert_eq!(
                simulation_token_balances(svm, &message, &pubkeys, &accounts)
                    .unwrap()
                    .len(),
                1
            );
            for (index, account_type) in [(0, AccountType::Account), (1, AccountType::Mint)] {
                let mut malformed = accounts.clone();
                let data = &mut malformed[index].as_mut().unwrap().data;
                data.resize(spl_token_interface::state::Account::LEN, 0);
                data.push(account_type as u8);
                assert!(
                    simulation_token_balances(svm, &message, &pubkeys, &malformed)
                        .unwrap()
                        .is_empty()
                );
            }
        });
    }

    #[test_case(TransactionVersion::Legacy(Legacy::Legacy) ; "Legacy transactions")]
    #[test_case(TransactionVersion::Number(0) ; "V0 transactions")]
    #[test_case(TransactionVersion::Number(1) ; "V1 transactions")]
    #[tokio::test(flavor = "multi_thread")]
    async fn test_simulate_transaction(version: TransactionVersion) {
        let payer = Keypair::new();
        let pk = Pubkey::new_unique();
        let lamports = LAMPORTS_PER_SOL;
        let setup = TestSetup::new_with_serial_vm_executor(SurfpoolFullRpc);
        let recent_blockhash = setup
            .context
            .svm_locker
            .with_svm_reader(|svm_reader| svm_reader.latest_blockhash());

        let _ = setup
            .rpc
            .request_airdrop(
                Some(setup.context.clone()),
                payer.pubkey().to_string(),
                2 * lamports,
                None,
            )
            .unwrap();

        let tx = match version {
            TransactionVersion::Legacy(_) => build_legacy_transaction(
                &payer.pubkey(),
                &[&payer.insecure_clone()],
                &[system_instruction::transfer(&payer.pubkey(), &pk, lamports)],
                &recent_blockhash,
            ),
            TransactionVersion::Number(0) => build_v0_transaction(
                &payer.pubkey(),
                &[&payer.insecure_clone()],
                &[system_instruction::transfer(&payer.pubkey(), &pk, lamports)],
                &recent_blockhash,
            ),
            TransactionVersion::Number(1) => build_v1_transaction(
                &payer.pubkey(),
                &[&payer.insecure_clone()],
                &[system_instruction::transfer(&payer.pubkey(), &pk, lamports)],
                &recent_blockhash,
            ),
            _ => unimplemented!(),
        };

        let locker = setup.context.svm_locker.clone();
        let keys = tx.message.static_account_keys().to_vec();
        let before = locker.with_svm_reader(|svm| {
            keys.iter()
                .map(|key| {
                    svm.get_account(key)
                        .unwrap()
                        .map_or(0, |account| account.lamports)
                })
                .collect::<Vec<_>>()
        });
        let simulation_res = setup
            .rpc
            .simulate_transaction(
                Some(setup.context),
                bs58::encode(wincode::serialize(&tx).unwrap()).into_string(),
                Some(RpcSimulateTransactionConfig {
                    sig_verify: true,
                    replace_recent_blockhash: false,
                    commitment: Some(CommitmentConfig::finalized()),
                    encoding: None,
                    accounts: Some(RpcSimulateTransactionAccountsConfig {
                        encoding: None,
                        addresses: vec![pk.to_string()],
                    }),
                    min_context_slot: None,
                    inner_instructions: false,
                }),
            )
            .await
            .unwrap();

        assert_eq!(
            simulation_res.value.err, None,
            "Unexpected simulation error"
        );
        assert_eq!(
            simulation_res.value.accounts,
            Some(vec![Some(UiAccount {
                lamports,
                data: UiAccountData::Binary(BASE64_STANDARD.encode(""), UiAccountEncoding::Base64),
                owner: system_program::id().to_string(),
                executable: false,
                rent_epoch: 18446744073709551615,
                space: Some(0),
            })]),
            "Wrong account content"
        );
        let result = &simulation_res.value;
        assert_eq!(result.fee, Some(5_000));
        assert_eq!(result.pre_balances.as_ref(), Some(&before));
        assert_eq!(result.pre_token_balances, Some(vec![]));
        assert_eq!(result.post_token_balances, Some(vec![]));
        assert_eq!(result.loaded_addresses, Some(UiLoadedAddresses::default()));
        let live_after_simulation = locker.with_svm_reader(|svm| {
            keys.iter()
                .map(|key| {
                    svm.get_account(key)
                        .unwrap()
                        .map_or(0, |account| account.lamports)
                })
                .collect::<Vec<_>>()
        });
        assert_eq!(
            live_after_simulation, before,
            "simulation must not commit balances"
        );
        let execution = locker
            .with_svm_writer(|svm| svm.send_transaction(tx, false, false))
            .unwrap();
        let live_after_execution = locker.with_svm_reader(|svm| {
            keys.iter()
                .map(|key| {
                    svm.get_account(key)
                        .unwrap()
                        .map_or(0, |account| account.lamports)
                })
                .collect::<Vec<_>>()
        });
        assert_eq!(result.fee, Some(execution.fee));
        assert_eq!(
            result.loaded_accounts_data_size,
            Some(execution.loaded_accounts_data_size)
        );
        assert_eq!(result.post_balances.as_ref(), Some(&live_after_execution));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn simulate_transaction_returns_requested_accounts_it_does_not_write_as_agave_does() {
        let payer = Keypair::new();
        let pk = Pubkey::new_unique();
        let lamports = LAMPORTS_PER_SOL;
        let setup = TestSetup::new_with_serial_vm_executor(SurfpoolFullRpc);
        let recent_blockhash = setup
            .context
            .svm_locker
            .with_svm_reader(|svm_reader| svm_reader.latest_blockhash());

        let _ = setup
            .rpc
            .request_airdrop(
                Some(setup.context.clone()),
                payer.pubkey().to_string(),
                2 * lamports,
                None,
            )
            .unwrap();

        let tx = build_legacy_transaction(
            &payer.pubkey(),
            &[&payer.insecure_clone()],
            &[system_instruction::transfer(&payer.pubkey(), &pk, lamports)],
            &recent_blockhash,
        );

        // pk is written; the System program is named by the transaction but only read; the Clock
        // sysvar is not named at all. Agave returns all three.
        let simulation_res = setup
            .rpc
            .simulate_transaction(
                Some(setup.context),
                bs58::encode(wincode::serialize(&tx).unwrap()).into_string(),
                Some(RpcSimulateTransactionConfig {
                    sig_verify: true,
                    replace_recent_blockhash: false,
                    commitment: Some(CommitmentConfig::finalized()),
                    encoding: None,
                    accounts: Some(RpcSimulateTransactionAccountsConfig {
                        encoding: None,
                        addresses: vec![
                            pk.to_string(),
                            system_program::id().to_string(),
                            solana_sdk_ids::sysvar::clock::ID.to_string(),
                        ],
                    }),
                    min_context_slot: None,
                    inner_instructions: false,
                }),
            )
            .await
            .unwrap();

        assert_eq!(
            simulation_res.value.err, None,
            "Unexpected simulation error"
        );
        let accounts = simulation_res
            .value
            .accounts
            .expect("accounts were requested");
        assert_eq!(accounts.len(), 3);
        assert_eq!(
            accounts[0].as_ref().map(|a| a.lamports),
            Some(lamports),
            "the written account's post-simulation state"
        );
        let system = accounts[1]
            .as_ref()
            .expect("a read-only account the transaction names");
        assert!(system.executable);
        assert_eq!(
            system.owner,
            solana_sdk_ids::native_loader::id().to_string()
        );
        let clock = accounts[2]
            .as_ref()
            .expect("an account the transaction does not name");
        assert_eq!(clock.owner, solana_sdk_ids::sysvar::id().to_string());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn simulate_transaction_rejects_requested_accounts_as_agave_does() {
        let payer = Keypair::new();
        let setup = TestSetup::new(SurfpoolFullRpc);
        let recent_blockhash = setup
            .context
            .svm_locker
            .with_svm_reader(|svm_reader| svm_reader.latest_blockhash());
        // Three accounts: the payer, the recipient and the System program.
        let tx = build_legacy_transaction(
            &payer.pubkey(),
            &[&payer.insecure_clone()],
            &[system_instruction::transfer(
                &payer.pubkey(),
                &Pubkey::new_unique(),
                LAMPORTS_PER_SOL,
            )],
            &recent_blockhash,
        );
        let data = bs58::encode(wincode::serialize(&tx).unwrap()).into_string();
        let simulate = |addresses: Vec<String>| {
            setup.rpc.simulate_transaction(
                Some(setup.context.clone()),
                data.clone(),
                Some(RpcSimulateTransactionConfig {
                    accounts: Some(RpcSimulateTransactionAccountsConfig {
                        encoding: None,
                        addresses,
                    }),
                    ..RpcSimulateTransactionConfig::default()
                }),
            )
        };

        let err = simulate(vec![system_program::id().to_string(); 4])
            .await
            .unwrap_err();
        assert_eq!(err.code, jsonrpc_core::ErrorCode::InvalidParams);
        assert_eq!(err.message, "Too many accounts provided; max 3");

        let err = simulate(vec!["not-an-address".to_string()])
            .await
            .unwrap_err();
        assert_eq!(err.code, jsonrpc_core::ErrorCode::InvalidParams);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn simulate_transaction_fetches_requested_accounts_from_the_datasource() {
        // An account only the datasource holds, which the transaction does not name: a forked
        // surfnet must fetch it before it can answer it.
        let remote_pk = Pubkey::new_unique();
        let remote_owner = Pubkey::new_unique();
        let remote_data = b"held by the datasource only".to_vec();
        let asked_for: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(vec![]));

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("test datasource should bind");
        let address = listener
            .local_addr()
            .expect("test datasource should have an address");
        let datasource = {
            let asked_for = asked_for.clone();
            let remote_pk = remote_pk.to_string();
            let account = serde_json::json!({
                "lamports": 4242,
                "data": [BASE64_STANDARD.encode(&remote_data), "base64"],
                "owner": remote_owner.to_string(),
                "executable": false,
                "rentEpoch": 0,
                "space": remote_data.len(),
            });
            tokio::spawn(async move {
                loop {
                    let Ok((mut stream, _)) = listener.accept().await else {
                        return;
                    };
                    let mut buf = vec![];
                    let mut chunk = [0; 4096];
                    let body = loop {
                        let n = stream.read(&mut chunk).await.unwrap_or(0);
                        if n == 0 {
                            break None;
                        }
                        buf.extend_from_slice(&chunk[..n]);
                        let text = String::from_utf8_lossy(&buf).to_string();
                        if let Some((head, body)) = text.split_once("\r\n\r\n") {
                            let len = head
                                .lines()
                                .find_map(|l| {
                                    l.to_ascii_lowercase()
                                        .strip_prefix("content-length:")
                                        .map(|v| v.trim().parse::<usize>().unwrap_or(0))
                                })
                                .unwrap_or(0);
                            if body.len() >= len {
                                break Some(body[..len].to_string());
                            }
                        }
                    };
                    let Some(body) = body else { continue };
                    let request: serde_json::Value =
                        serde_json::from_str(&body).expect("the datasource gets JSON-RPC");
                    let result = if request["method"] == "getMultipleAccounts" {
                        let keys: Vec<String> = request["params"][0]
                            .as_array()
                            .map(|a| {
                                a.iter()
                                    .filter_map(|k| k.as_str().map(str::to_string))
                                    .collect()
                            })
                            .unwrap_or_default();
                        asked_for.lock().unwrap().extend(keys.iter().cloned());
                        let value: Vec<serde_json::Value> = keys
                            .iter()
                            .map(|k| {
                                if *k == remote_pk {
                                    account.clone()
                                } else {
                                    serde_json::Value::Null
                                }
                            })
                            .collect();
                        serde_json::json!({"context": {"slot": 1}, "value": value})
                    } else {
                        serde_json::Value::Null
                    };
                    let response = serde_json::json!({
                        "jsonrpc": "2.0", "id": request["id"], "result": result,
                    })
                    .to_string();
                    let _ = stream
                        .write_all(
                            format!(
                                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}",
                                response.len(),
                                response
                            )
                            .as_bytes(),
                        )
                        .await;
                }
            })
        };

        let payer = Keypair::new();
        let pk = Pubkey::new_unique();
        let lamports = LAMPORTS_PER_SOL;
        let mut setup = TestSetup::new_with_serial_vm_executor(SurfpoolFullRpc);
        let recent_blockhash = setup
            .context
            .svm_locker
            .with_svm_reader(|svm_reader| svm_reader.latest_blockhash());
        // Both transaction accounts exist locally, so the datasource is asked only for remote_pk.
        for key in [payer.pubkey(), pk] {
            let _ = setup
                .rpc
                .request_airdrop(
                    Some(setup.context.clone()),
                    key.to_string(),
                    2 * lamports,
                    None,
                )
                .unwrap();
        }
        setup.context.remote_rpc_client =
            Some(SurfnetRemoteClient::new(format!("http://{address}")));

        let tx = build_legacy_transaction(
            &payer.pubkey(),
            &[&payer.insecure_clone()],
            &[system_instruction::transfer(&payer.pubkey(), &pk, lamports)],
            &recent_blockhash,
        );
        let simulation_res = setup
            .rpc
            .simulate_transaction(
                Some(setup.context),
                bs58::encode(wincode::serialize(&tx).unwrap()).into_string(),
                Some(RpcSimulateTransactionConfig {
                    sig_verify: true,
                    commitment: Some(CommitmentConfig::confirmed()),
                    accounts: Some(RpcSimulateTransactionAccountsConfig {
                        encoding: None,
                        addresses: vec![remote_pk.to_string()],
                    }),
                    ..RpcSimulateTransactionConfig::default()
                }),
            )
            .await
            .unwrap();
        datasource.abort();

        assert_eq!(
            simulation_res.value.err, None,
            "Unexpected simulation error"
        );
        assert!(
            asked_for.lock().unwrap().contains(&remote_pk.to_string()),
            "the datasource was never asked for the requested account"
        );
        assert_eq!(
            simulation_res.value.accounts,
            Some(vec![Some(UiAccount {
                lamports: 4242,
                data: UiAccountData::Binary(
                    BASE64_STANDARD.encode(&remote_data),
                    UiAccountEncoding::Base64
                ),
                owner: remote_owner.to_string(),
                executable: false,
                rent_epoch: 0,
                space: Some(remote_data.len() as u64),
            })]),
            "the requested account as the datasource holds it"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_simulate_transaction_oversized_base64_returns_invalid_params() {
        let setup = TestSetup::new(SurfpoolFullRpc);
        let oversized_encoded_len = MAX_TRANSACTION_SIZE.div_ceil(3) * 4 + 1;

        let err = setup
            .rpc
            .simulate_transaction(
                Some(setup.context),
                "A".repeat(oversized_encoded_len),
                Some(RpcSimulateTransactionConfig {
                    encoding: Some(UiTransactionEncoding::Base64),
                    ..RpcSimulateTransactionConfig::default()
                }),
            )
            .await
            .unwrap_err();

        assert_eq!(err.code, jsonrpc_core::ErrorCode::InvalidParams);
        assert!(
            err.message.contains("base64 encoded"),
            "expected base64 size validation error, got: {}",
            err.message
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_simulate_transaction_no_signers() {
        let payer = Keypair::new();
        let pk = Pubkey::new_unique();
        let lamports = LAMPORTS_PER_SOL;
        let setup = TestSetup::new_with_serial_vm_executor(SurfpoolFullRpc);
        setup
            .context
            .svm_locker
            .with_svm_writer(|svm_writer| svm_writer.inner.set_sigverify(false));
        let recent_blockhash = setup
            .context
            .svm_locker
            .with_svm_reader(|svm_reader| svm_reader.latest_blockhash());

        let _ = setup
            .rpc
            .request_airdrop(
                Some(setup.context.clone()),
                payer.pubkey().to_string(),
                2 * lamports,
                None,
            )
            .unwrap();
        //build_legacy_transaction
        let mut msg = LegacyMessage::new(
            &[system_instruction::transfer(&payer.pubkey(), &pk, lamports)],
            Some(&payer.pubkey()),
        );
        msg.recent_blockhash = recent_blockhash;
        let tx = Transaction::new_unsigned(msg);

        let simulation_res = setup
            .rpc
            .simulate_transaction(
                Some(setup.context),
                bs58::encode(bincode::serialize(&tx).unwrap()).into_string(),
                Some(RpcSimulateTransactionConfig {
                    sig_verify: false,
                    replace_recent_blockhash: false,
                    commitment: Some(CommitmentConfig::finalized()),
                    encoding: None,
                    accounts: Some(RpcSimulateTransactionAccountsConfig {
                        encoding: None,
                        addresses: vec![pk.to_string()],
                    }),
                    min_context_slot: None,
                    inner_instructions: false,
                }),
            )
            .await
            .unwrap();

        assert_eq!(
            simulation_res.value.err, None,
            "Unexpected simulation error"
        );
        assert_eq!(
            simulation_res.value.accounts,
            Some(vec![Some(UiAccount {
                lamports,
                data: UiAccountData::Binary(BASE64_STANDARD.encode(""), UiAccountEncoding::Base64),
                owner: system_program::id().to_string(),
                executable: false,
                rent_epoch: 18446744073709551615,
                space: Some(0),
            })]),
            "Wrong account content"
        );
    }
    #[tokio::test(flavor = "multi_thread")]
    async fn test_simulate_transaction_no_signers_err() {
        let payer = Keypair::new();
        let pk = Pubkey::new_unique();
        let lamports = LAMPORTS_PER_SOL;
        let setup = TestSetup::new_with_serial_vm_executor(SurfpoolFullRpc);
        let recent_blockhash = setup
            .context
            .svm_locker
            .with_svm_reader(|svm_reader| svm_reader.latest_blockhash());

        let _ = setup
            .rpc
            .request_airdrop(
                Some(setup.context.clone()),
                payer.pubkey().to_string(),
                2 * lamports,
                None,
            )
            .unwrap();
        setup
            .context
            .svm_locker
            .with_svm_writer(|svm_writer| svm_writer.inner.set_sigverify(false));

        //build_legacy_transaction
        let mut msg = LegacyMessage::new(
            &[system_instruction::transfer(&payer.pubkey(), &pk, lamports)],
            Some(&payer.pubkey()),
        );
        msg.recent_blockhash = recent_blockhash;
        let tx = Transaction::new_unsigned(msg);

        let simulation_res = setup
            .rpc
            .simulate_transaction(
                Some(setup.context),
                bs58::encode(bincode::serialize(&tx).unwrap()).into_string(),
                Some(RpcSimulateTransactionConfig {
                    sig_verify: true,
                    replace_recent_blockhash: false,
                    commitment: Some(CommitmentConfig::finalized()),
                    encoding: None,
                    accounts: Some(RpcSimulateTransactionAccountsConfig {
                        encoding: None,
                        addresses: vec![pk.to_string()],
                    }),
                    min_context_slot: None,
                    inner_instructions: false,
                }),
            )
            .await
            .unwrap();

        assert_eq!(
            simulation_res.value.err,
            Some(TransactionError::SignatureFailure.into())
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_simulate_transaction_failure_returns_null_accounts() {
        let payer = Keypair::new();
        let recipient = Pubkey::new_unique();
        let setup = TestSetup::new_with_serial_vm_executor(SurfpoolFullRpc);
        let recent_blockhash = setup
            .context
            .svm_locker
            .with_svm_reader(|svm_reader| svm_reader.latest_blockhash());

        let _ = setup
            .rpc
            .request_airdrop(
                Some(setup.context.clone()),
                payer.pubkey().to_string(),
                LAMPORTS_PER_SOL,
                None,
            )
            .unwrap();

        // Transfer more than the payer holds, so the simulation fails.
        let mut msg = LegacyMessage::new(
            &[system_instruction::transfer(
                &payer.pubkey(),
                &recipient,
                10 * LAMPORTS_PER_SOL,
            )],
            Some(&payer.pubkey()),
        );
        msg.recent_blockhash = recent_blockhash;
        let tx = Transaction::new(&[&payer], msg, recent_blockhash);

        let simulation_res = setup
            .rpc
            .simulate_transaction(
                Some(setup.context),
                bs58::encode(bincode::serialize(&tx).unwrap()).into_string(),
                Some(RpcSimulateTransactionConfig {
                    sig_verify: false,
                    replace_recent_blockhash: false,
                    commitment: Some(CommitmentConfig::finalized()),
                    encoding: None,
                    accounts: Some(RpcSimulateTransactionAccountsConfig {
                        encoding: None,
                        addresses: vec![payer.pubkey().to_string(), recipient.to_string()],
                    }),
                    min_context_slot: None,
                    inner_instructions: false,
                }),
            )
            .await
            .unwrap();

        assert!(simulation_res.value.err.is_some());
        assert_eq!(simulation_res.value.accounts, Some(vec![None, None]));
    }

    #[test_case(spl_token_interface::id(); "legacy token")]
    #[test_case(spl_token_2022_interface::id(); "Token-2022")]
    #[tokio::test(flavor = "multi_thread")]
    async fn test_simulation_metadata_alt_token_balances(token_program: Pubkey) {
        use solana_program_pack::Pack;

        let setup = TestSetup::new(SurfpoolFullRpc);
        let payer = Keypair::new();
        let mint = Pubkey::new_unique();
        let source = Pubkey::new_unique();
        let destination = Pubkey::new_unique();
        let recipient = Pubkey::new_unique();
        let table = Pubkey::new_unique();
        let clock = solana_sdk_ids::sysvar::clock::id();
        let addresses = vec![source, destination, mint, clock];
        let mut mint_data = vec![0; spl_token_interface::state::Mint::LEN];
        spl_token_interface::state::Mint {
            supply: 3_000_000,
            decimals: 6,
            is_initialized: true,
            ..Default::default()
        }
        .pack_into_slice(&mut mint_data);
        let locker = setup.context.svm_locker.clone();
        locker.with_svm_writer(|svm| {
            let account = |owner, data| Account {
                lamports: LAMPORTS_PER_SOL,
                data,
                owner,
                executable: false,
                rent_epoch: 0,
            };
            svm.set_account(&payer.pubkey(), account(system_program::id(), vec![]))
                .unwrap();
            svm.set_account(&mint, account(token_program, mint_data))
                .unwrap();
            for (key, owner, amount) in [
                (source, payer.pubkey(), 2_000_000),
                (destination, recipient, 1_000_000),
            ] {
                let mut token = TokenAccount::new(&token_program, owner, mint, None);
                token.set_amount(amount);
                svm.set_account(&key, account(token_program, token.pack_into_vec()))
                    .unwrap();
            }
            let lookup = AddressLookupTable {
                meta: LookupTableMeta::default(),
                addresses: addresses.clone().into(),
            };
            svm.set_account(
                &table,
                account(
                    solana_address_lookup_table_interface::program::id(),
                    lookup.serialize_for_tests().unwrap(),
                ),
            )
            .unwrap();
        });
        let mut transfer = spl_token_2022_interface::instruction::transfer_checked(
            &token_program,
            &source,
            &mint,
            &destination,
            &payer.pubkey(),
            &[],
            100_000,
            6,
        )
        .unwrap();
        transfer
            .accounts
            .push(AccountMeta::new_readonly(clock, false));
        let blockhash = locker.with_svm_reader(|svm| svm.latest_blockhash());
        let message = V0Message::try_compile(
            &payer.pubkey(),
            &[transfer.clone()],
            &[AddressLookupTableAccount {
                key: table,
                addresses: addresses.clone(),
            }],
            blockhash,
        )
        .unwrap();
        let static_len = message.account_keys.len();
        let tx = VersionedTransaction::try_new(VersionedMessage::V0(message), &[&payer]).unwrap();
        let simulation = setup
            .rpc
            .simulate_transaction(
                Some(setup.context.clone()),
                bs58::encode(wincode::serialize(&tx).unwrap()).into_string(),
                None,
            )
            .await
            .unwrap()
            .value;
        assert_eq!(simulation.err, None);
        assert_eq!(simulation.fee, Some(5_000));
        assert_eq!(
            simulation.loaded_addresses,
            Some(UiLoadedAddresses {
                writable: vec![source.to_string(), destination.to_string()],
                readonly: vec![mint.to_string(), clock.to_string()],
            })
        );
        let pre = simulation.pre_token_balances.as_ref().unwrap();
        let post = simulation.post_token_balances.as_ref().unwrap();
        assert_eq!(pre.len(), 2);
        assert_eq!(post.len(), 2);
        for (balance, index, amount, owner) in [
            (&pre[0], static_len, "2000000", payer.pubkey()),
            (&pre[1], static_len + 1, "1000000", recipient),
            (&post[0], static_len, "1900000", payer.pubkey()),
            (&post[1], static_len + 1, "1100000", recipient),
        ] {
            assert_eq!(balance.account_index, index as u8);
            assert_eq!(balance.mint, mint.to_string());
            assert_eq!(balance.ui_token_amount.amount, amount);
            assert_eq!(balance.ui_token_amount.decimals, 6);
            assert_eq!(balance.owner, OptionSerializer::Some(owner.to_string()));
            assert_eq!(
                balance.program_id,
                OptionSerializer::Some(token_program.to_string())
            );
        }
        let failed_message = V0Message::try_compile(
            &payer.pubkey(),
            &[
                transfer,
                system_instruction::transfer(&payer.pubkey(), &recipient, 2 * LAMPORTS_PER_SOL),
            ],
            &[AddressLookupTableAccount {
                key: table,
                addresses,
            }],
            blockhash,
        )
        .unwrap();
        let failed_tx =
            VersionedTransaction::try_new(VersionedMessage::V0(failed_message), &[&payer]).unwrap();
        let failed = setup
            .rpc
            .simulate_transaction(
                Some(setup.context.clone()),
                bs58::encode(wincode::serialize(&failed_tx).unwrap()).into_string(),
                None,
            )
            .await
            .unwrap()
            .value;
        assert!(failed.err.is_some());
        assert_eq!(failed.fee, Some(5_000));
        let mut rollback = failed.pre_balances.clone().unwrap();
        rollback[0] -= 5_000;
        assert_eq!(failed.post_balances, Some(rollback));
        let tokens = failed.pre_token_balances.as_ref().unwrap();
        assert_eq!(tokens.len(), 2);
        assert_eq!(tokens[0].ui_token_amount.amount, "2000000");
        assert_eq!(tokens[1].ui_token_amount.amount, "1000000");
        assert_eq!(failed.post_token_balances.as_ref(), Some(tokens));

        let read_amount = |key: &Pubkey| {
            locker.with_svm_reader(|svm| {
                TokenAccount::unpack(&svm.get_account(key).unwrap().unwrap().data)
                    .unwrap()
                    .amount()
            })
        };
        assert_eq!(read_amount(&source), 2_000_000);
        assert_eq!(read_amount(&destination), 1_000_000);
        locker
            .with_svm_writer(|svm| svm.send_transaction(tx, false, false))
            .unwrap();
        assert_eq!(read_amount(&source), 1_900_000);
        assert_eq!(read_amount(&destination), 1_100_000);

        // Closing an account must remove its post-token entry, rather than pairing
        // the remaining accounts with pre-token mints by vector position.
        let cleanup = build_legacy_transaction(
            &payer.pubkey(),
            &[&payer],
            &[
                spl_token_2022_interface::instruction::burn(
                    &token_program,
                    &source,
                    &mint,
                    &payer.pubkey(),
                    &[],
                    1_900_000,
                )
                .unwrap(),
                spl_token_2022_interface::instruction::close_account(
                    &token_program,
                    &source,
                    &payer.pubkey(),
                    &payer.pubkey(),
                    &[],
                )
                .unwrap(),
            ],
            &blockhash,
        );
        let cleanup_result = setup
            .rpc
            .simulate_transaction(
                Some(setup.context),
                bs58::encode(wincode::serialize(&cleanup).unwrap()).into_string(),
                None,
            )
            .await
            .unwrap()
            .value;
        assert_eq!(cleanup_result.err, None);
        assert_eq!(cleanup_result.pre_token_balances.as_ref().unwrap().len(), 1);
        assert_eq!(cleanup_result.post_token_balances, Some(vec![]));
        assert_eq!(read_amount(&source), 1_900_000);
    }

    #[test_case(spl_token_interface::id(); "legacy token")]
    #[test_case(spl_token_2022_interface::id(); "Token-2022")]
    #[tokio::test(flavor = "multi_thread")]
    async fn test_simulation_metadata_new_mint_and_account(token_program: Pubkey) {
        use solana_program_pack::Pack;
        let setup = TestSetup::new(SurfpoolFullRpc);
        let payer = Keypair::new();
        let mint = Keypair::new();
        let token = Keypair::new();
        let locker = setup.context.svm_locker.clone();
        locker
            .airdrop(&payer.pubkey(), 10 * LAMPORTS_PER_SOL)
            .unwrap()
            .unwrap();
        let (mint_rent, account_rent, blockhash) = locker.with_svm_reader(|svm| {
            (
                svm.inner
                    .minimum_balance_for_rent_exemption(spl_token_interface::state::Mint::LEN),
                svm.inner
                    .minimum_balance_for_rent_exemption(spl_token_interface::state::Account::LEN),
                svm.latest_blockhash(),
            )
        });
        let tx = build_legacy_transaction(
            &payer.pubkey(),
            &[&payer, &mint, &token],
            &[
                system_instruction::create_account(
                    &payer.pubkey(),
                    &mint.pubkey(),
                    mint_rent,
                    spl_token_interface::state::Mint::LEN as u64,
                    &token_program,
                ),
                spl_token_2022_interface::instruction::initialize_mint2(
                    &token_program,
                    &mint.pubkey(),
                    &payer.pubkey(),
                    None,
                    6,
                )
                .unwrap(),
                system_instruction::create_account(
                    &payer.pubkey(),
                    &token.pubkey(),
                    account_rent,
                    spl_token_interface::state::Account::LEN as u64,
                    &token_program,
                ),
                spl_token_2022_interface::instruction::initialize_account3(
                    &token_program,
                    &token.pubkey(),
                    &mint.pubkey(),
                    &payer.pubkey(),
                )
                .unwrap(),
                spl_token_2022_interface::instruction::mint_to(
                    &token_program,
                    &mint.pubkey(),
                    &token.pubkey(),
                    &payer.pubkey(),
                    &[],
                    123_456,
                )
                .unwrap(),
            ],
            &blockhash,
        );
        let keys = tx.message.static_account_keys();
        let token_index = keys.iter().position(|key| *key == token.pubkey()).unwrap();
        let result = setup
            .rpc
            .simulate_transaction(
                Some(setup.context),
                bs58::encode(wincode::serialize(&tx).unwrap()).into_string(),
                None,
            )
            .await
            .unwrap()
            .value;
        assert_eq!(result.err, None);
        assert_eq!(result.fee, Some(15_000));
        assert_eq!(result.pre_token_balances, Some(vec![]));
        let tokens = result.post_token_balances.unwrap();
        assert_eq!(tokens.len(), 1);
        assert_eq!(tokens[0].account_index, token_index as u8);
        assert_eq!(tokens[0].mint, mint.pubkey().to_string());
        assert_eq!(tokens[0].ui_token_amount.amount, "123456");
        assert_eq!(tokens[0].ui_token_amount.decimals, 6);
        assert_eq!(tokens[0].ui_token_amount.ui_amount_string, "0.123456");
        locker.with_svm_reader(|svm| {
            assert!(svm.get_account(&mint.pubkey()).unwrap().is_none());
            assert!(svm.get_account(&token.pubkey()).unwrap().is_none());
        });
    }

    #[test_case(false; "instruction failure")]
    #[test_case(true; "expired blockhash")]
    #[tokio::test(flavor = "multi_thread")]
    async fn test_simulation_metadata_failure_has_no_invented_post_state(expired: bool) {
        let setup = TestSetup::new(SurfpoolFullRpc);
        let payer = Keypair::new();
        let recipient = Pubkey::new_unique();
        let locker = setup.context.svm_locker.clone();
        locker
            .airdrop(&payer.pubkey(), LAMPORTS_PER_SOL)
            .unwrap()
            .unwrap();
        let blockhash = if expired {
            Hash::new_unique()
        } else {
            locker.with_svm_reader(|svm| svm.latest_blockhash())
        };
        let tx = build_legacy_transaction(
            &payer.pubkey(),
            &[&payer],
            &[
                system_instruction::transfer(&payer.pubkey(), &recipient, 1_000_000),
                system_instruction::transfer(&payer.pubkey(), &recipient, 2 * LAMPORTS_PER_SOL),
            ],
            &blockhash,
        );
        let before = locker
            .with_svm_reader(|svm| svm.get_account(&payer.pubkey()).unwrap().unwrap().lamports);
        let result = setup
            .rpc
            .simulate_transaction(
                Some(setup.context),
                bs58::encode(wincode::serialize(&tx).unwrap()).into_string(),
                None,
            )
            .await
            .unwrap()
            .value;
        if expired {
            assert_eq!(result.err, Some(TransactionError::BlockhashNotFound.into()));
        } else {
            assert!(result.err.is_some());
        }
        assert_eq!(result.fee, (!expired).then_some(5_000));
        let pre = result.pre_balances.unwrap();
        let mut post = pre.clone();
        assert_eq!(pre[0], before);
        post[0] -= if expired { 0 } else { 5_000 };
        assert_eq!(result.post_balances, Some(post));
        assert_eq!(result.pre_token_balances, Some(vec![]));
        assert_eq!(result.post_token_balances, Some(vec![]));
        assert_eq!(result.loaded_addresses, Some(UiLoadedAddresses::default()));
        locker.with_svm_reader(|svm| {
            assert_eq!(
                svm.get_account(&payer.pubkey()).unwrap().unwrap().lamports,
                before
            );
            assert!(svm.get_account(&recipient).unwrap().is_none());
        });
    }

    #[test_case(spl_token_interface::id(), false; "legacy recipient")]
    #[test_case(spl_token_interface::id(), true; "legacy readonly")]
    #[test_case(spl_token_2022_interface::id(), false; "token 2022 recipient")]
    #[test_case(spl_token_2022_interface::id(), true; "token 2022 readonly")]
    #[tokio::test(flavor = "multi_thread")]
    async fn test_simulation_metadata_without_token_program(
        token_program: Pubkey,
        unrelated: bool,
    ) {
        let setup = TestSetup::new(SurfpoolFullRpc);
        let payer = Keypair::new();
        let mint = Pubkey::new_unique();
        let recipient = Pubkey::new_unique();
        let locker = setup.context.svm_locker.clone();
        locker.with_svm_writer(|svm| {
            let account = |lamports, owner, data| Account {
                lamports,
                data,
                owner,
                executable: false,
                rent_epoch: 0,
            };
            svm.set_account(
                &payer.pubkey(),
                account(LAMPORTS_PER_SOL, system_program::id(), vec![]),
            )
            .unwrap();
            let mut mint_data = vec![0; spl_token_interface::state::Mint::LEN];
            solana_program_pack::Pack::pack_into_slice(
                &spl_token_interface::state::Mint {
                    decimals: 6,
                    is_initialized: true,
                    ..Default::default()
                },
                &mut mint_data,
            );
            svm.set_account(&mint, account(LAMPORTS_PER_SOL, token_program, mint_data))
                .unwrap();
            let mut token = TokenAccount::new(&token_program, payer.pubkey(), mint, None);
            token.set_amount(123_456);
            svm.set_account(
                &recipient,
                account(LAMPORTS_PER_SOL, token_program, token.pack_into_vec()),
            )
            .unwrap();
        });
        let blockhash = locker.with_svm_reader(|svm| svm.latest_blockhash());
        let mut ix = if unrelated {
            let mut ix =
                system_instruction::transfer(&payer.pubkey(), &Pubkey::new_unique(), 1_000_000);
            ix.accounts
                .push(AccountMeta::new_readonly(recipient, false));
            ix
        } else {
            system_instruction::transfer(&payer.pubkey(), &recipient, 1)
        };
        // Include the mint as well, so absence of a mint cannot explain empty balances.
        ix.accounts.push(AccountMeta::new_readonly(mint, false));
        let tx = build_legacy_transaction(&payer.pubkey(), &[&payer], &[ix], &blockhash);
        assert!(!tx.message.static_account_keys().contains(&token_program));
        let result = setup
            .rpc
            .simulate_transaction(
                Some(setup.context),
                bs58::encode(wincode::serialize(&tx).unwrap()).into_string(),
                None,
            )
            .await
            .unwrap()
            .value;
        assert_eq!(result.err, None);
        assert_eq!(result.pre_token_balances, Some(vec![]));
        assert_eq!(result.post_token_balances, Some(vec![]));
    }

    #[test_case(spl_token_interface::id(), false; "legacy system mint")]
    #[test_case(spl_token_interface::id(), true; "legacy other token mint")]
    #[test_case(spl_token_2022_interface::id(), false; "token 2022 system mint")]
    #[test_case(spl_token_2022_interface::id(), true; "token 2022 other token mint")]
    #[tokio::test(flavor = "multi_thread")]
    async fn test_simulation_metadata_mint_owner_mismatch(
        token_program: Pubkey,
        other_token_program: bool,
    ) {
        let setup = TestSetup::new(SurfpoolFullRpc);
        let payer = Keypair::new();
        let mint = Pubkey::new_unique();
        let recipient = Pubkey::new_unique();
        let locker = setup.context.svm_locker.clone();
        locker.with_svm_writer(|svm| {
            let account = |owner, data| Account {
                lamports: LAMPORTS_PER_SOL,
                data,
                owner,
                executable: false,
                rent_epoch: 0,
            };
            svm.set_account(&payer.pubkey(), account(system_program::id(), vec![]))
                .unwrap();
            let mut mint_data = vec![0; spl_token_interface::state::Mint::LEN];
            solana_program_pack::Pack::pack_into_slice(
                &spl_token_interface::state::Mint {
                    decimals: 6,
                    is_initialized: true,
                    ..Default::default()
                },
                &mut mint_data,
            );
            let mint_program = if other_token_program {
                if token_program == spl_token_interface::id() {
                    spl_token_2022_interface::id()
                } else {
                    spl_token_interface::id()
                }
            } else {
                system_program::id()
            };
            svm.set_account(&mint, account(mint_program, mint_data))
                .unwrap();
            let mut token = TokenAccount::new(&token_program, payer.pubkey(), mint, None);
            token.set_amount(987_654);
            svm.set_account(&recipient, account(token_program, token.pack_into_vec()))
                .unwrap();
        });
        let blockhash = locker.with_svm_reader(|svm| svm.latest_blockhash());
        let mut ix = system_instruction::transfer(&payer.pubkey(), &recipient, 1);
        ix.accounts
            .push(AccountMeta::new_readonly(token_program, false));
        let tx = build_legacy_transaction(&payer.pubkey(), &[&payer], &[ix], &blockhash);
        assert!(tx.message.static_account_keys().contains(&token_program));
        let result = setup
            .rpc
            .simulate_transaction(
                Some(setup.context),
                bs58::encode(wincode::serialize(&tx).unwrap()).into_string(),
                None,
            )
            .await
            .unwrap()
            .value;
        assert_eq!(result.err, None);
        assert_eq!(result.pre_token_balances, Some(vec![]));
        assert_eq!(result.post_token_balances, Some(vec![]));
    }

    #[test_case("instruction", Some(5_000); "executed instruction")]
    #[test_case("priority", Some(20_000); "executed priority fee")]
    #[test_case("post_rent", Some(5_000); "post execution rent")]
    #[test_case("program", Some(5_000); "fees only invalid program")]
    #[test_case("unsigned_program", Some(5_000); "unsigned fees only invalid program")]
    #[test_case("data_limit", Some(5_000); "fees only loaded data limit")]
    #[test_case("unsigned_data_limit", Some(5_000); "unsigned fees only loaded data limit")]
    #[test_case("poor_payer", None; "insufficient fee funds")]
    #[test_case("payer_rent", None; "pre execution payer rent")]
    #[test_case("blockhash", None; "expired blockhash")]
    #[test_case("signature", None; "invalid signature")]
    #[test_case("budget", None; "invalid compute budget")]
    #[tokio::test(flavor = "multi_thread")]
    async fn test_simulation_metadata_failure_fee_stage(case: &str, expected_fee: Option<u64>) {
        let setup = TestSetup::new(SurfpoolFullRpc);
        let payer = Keypair::new();
        let recipient = Pubkey::new_unique();
        let locker = setup.context.svm_locker.clone();
        let payer_balance = match case {
            "poor_payer" => 1,
            "payer_rent" => {
                locker.with_svm_reader(|svm| svm.inner.minimum_balance_for_rent_exemption(0))
            }
            _ => LAMPORTS_PER_SOL,
        };
        locker
            .with_svm_writer(|svm| {
                svm.set_account(
                    &payer.pubkey(),
                    Account {
                        lamports: payer_balance,
                        data: vec![],
                        owner: system_program::id(),
                        executable: false,
                        rent_epoch: 0,
                    },
                )
            })
            .unwrap();
        let mut instructions = vec![];
        if case == "priority" {
            instructions.extend([
                ComputeBudgetInstruction::set_compute_unit_limit(300_000),
                ComputeBudgetInstruction::set_compute_unit_price(50_000),
            ]);
        } else if case == "budget" {
            instructions.push(ComputeBudgetInstruction::request_heap_frame(1_024));
        } else if case.ends_with("data_limit") {
            instructions.push(ComputeBudgetInstruction::set_loaded_accounts_data_size_limit(1));
        }
        instructions.push(system_instruction::transfer(
            &payer.pubkey(),
            &recipient,
            if case == "post_rent" {
                1
            } else {
                2 * LAMPORTS_PER_SOL
            },
        ));
        if case.ends_with("program") {
            instructions.push(Instruction::new_with_bytes(
                Pubkey::new_unique(),
                &[],
                vec![],
            ));
        }
        let blockhash = if case == "blockhash" {
            Hash::new_unique()
        } else {
            locker.with_svm_reader(|svm| svm.latest_blockhash())
        };
        let mut tx =
            build_legacy_transaction(&payer.pubkey(), &[&payer], &instructions, &blockhash);
        let sig_verify = case == "signature";
        if sig_verify || case.starts_with("unsigned_") {
            tx.signatures[0] = Default::default();
        }
        let direct = locker
            .with_svm_reader(|svm| svm.simulate_transaction(tx.clone(), sig_verify))
            .unwrap_err();
        match case {
            "poor_payer" => {
                assert_eq!(direct.err, TransactionError::InsufficientFundsForFee);
                // A calculated nonzero fee does not prove the payer was accepted.
                assert_eq!(direct.meta.fee, 5_000);
            }
            "payer_rent" | "post_rent" => assert!(matches!(
                direct.err,
                TransactionError::InsufficientFundsForRent { .. }
            )),
            "program" | "unsigned_program" => {
                assert_eq!(direct.err, TransactionError::ProgramAccountNotFound);
                assert!(direct.meta.logs.is_empty());
                assert_eq!(direct.meta.compute_units_consumed, 0);
            }
            "data_limit" | "unsigned_data_limit" => {
                assert_eq!(
                    direct.err,
                    TransactionError::MaxLoadedAccountsDataSizeExceeded
                );
                assert!(direct.meta.logs.is_empty());
                assert_eq!(direct.meta.compute_units_consumed, 0);
            }
            "blockhash" => assert_eq!(direct.err, TransactionError::BlockhashNotFound),
            "signature" => assert_eq!(direct.err, TransactionError::SignatureFailure),
            "budget" => {
                assert!(matches!(direct.err, TransactionError::InstructionError(..)));
                assert_eq!(direct.meta.fee, 0);
            }
            _ => assert!(matches!(direct.err, TransactionError::InstructionError(..))),
        }
        let result = setup
            .rpc
            .simulate_transaction(
                Some(setup.context),
                bs58::encode(wincode::serialize(&tx).unwrap()).into_string(),
                Some(RpcSimulateTransactionConfig {
                    sig_verify,
                    ..Default::default()
                }),
            )
            .await
            .unwrap()
            .value;
        assert_eq!(result.err, Some(direct.err.into()));
        assert_eq!(result.fee, expected_fee);
        assert_eq!(
            result.loaded_accounts_data_size,
            Some(direct.meta.loaded_accounts_data_size)
        );
        if case == "signature" {
            assert_eq!(result.pre_balances, None);
            assert_eq!(result.post_balances, None);
            assert_eq!(result.pre_token_balances, None);
            assert_eq!(result.post_token_balances, None);
        } else {
            let pre = result.pre_balances.unwrap();
            assert_eq!(pre.len(), tx.message.static_account_keys().len());
            assert_eq!(pre[0], payer_balance);
            let mut post = pre;
            post[0] -= expected_fee.unwrap_or(0);
            assert_eq!(result.post_balances, Some(post));
            assert_eq!(result.pre_token_balances, Some(vec![]));
            assert_eq!(result.post_token_balances, Some(vec![]));
        }
        locker.with_svm_reader(|svm| {
            assert_eq!(
                svm.get_account(&payer.pubkey()).unwrap().unwrap().lamports,
                payer_balance
            );
            assert!(svm.get_account(&recipient).unwrap().is_none());
        });
        if let Some(fee) = expected_fee {
            let sent = locker
                .with_svm_writer(|svm| svm.send_transaction(tx, false, false))
                .unwrap_err();
            assert_eq!(sent.meta.fee, fee);
            locker.with_svm_reader(|svm| {
                assert_eq!(
                    svm.get_account(&payer.pubkey()).unwrap().unwrap().lamports,
                    payer_balance - fee
                );
                assert!(svm.get_account(&recipient).unwrap().is_none());
            });
        }
    }

    /// SIMD-0186, as Agave's `load_transaction_accounts` counts it: each loaded account costs 64
    /// bytes plus its data (nothing if it does not exist), a loader-v3 program also costs its
    /// programdata, and each address lookup table costs a flat 8248 bytes.
    #[tokio::test(flavor = "multi_thread")]
    async fn test_simulate_transaction_loaded_accounts_data_size() {
        let setup = TestSetup::new(SurfpoolFullRpc);
        let payer = Keypair::new();
        let recipient = Pubkey::new_unique();
        let (program, programdata, table) = (
            Pubkey::new_unique(),
            Pubkey::new_unique(),
            Pubkey::new_unique(),
        );
        let program_data = bincode::serialize(&UpgradeableLoaderState::Program {
            programdata_address: programdata,
        })
        .unwrap();
        let programdata_len = 1_000;
        let system_program_len = setup.context.svm_locker.with_svm_writer(|svm| {
            let account = |owner, data| Account {
                lamports: LAMPORTS_PER_SOL,
                data,
                owner,
                executable: false,
                rent_epoch: 0,
            };
            svm.set_account(&payer.pubkey(), account(system_program::id(), vec![]))
                .unwrap();
            // Not executable, so the surfnet does not load it as a program; SIMD-0186 counts
            // its programdata all the same.
            svm.set_account(
                &program,
                account(bpf_loader_upgradeable::id(), program_data.clone()),
            )
            .unwrap();
            svm.set_account(
                &programdata,
                account(bpf_loader_upgradeable::id(), vec![0; programdata_len]),
            )
            .unwrap();
            let lookup_table = AddressLookupTable {
                meta: LookupTableMeta::default(),
                addresses: vec![recipient].into(),
            };
            svm.set_account(
                &table,
                account(
                    solana_address_lookup_table_interface::program::id(),
                    lookup_table.serialize_for_tests().unwrap(),
                ),
            )
            .unwrap();
            svm.get_account(&system_program::id())
                .unwrap()
                .unwrap()
                .data
                .len()
        });

        let mut transfer = system_instruction::transfer(&payer.pubkey(), &recipient, 1_000_000);
        transfer
            .accounts
            .push(AccountMeta::new_readonly(program, false));
        let blockhash = setup
            .context
            .svm_locker
            .with_svm_reader(|svm| svm.latest_blockhash());
        let message = V0Message::try_compile(
            &payer.pubkey(),
            &[transfer],
            &[AddressLookupTableAccount {
                key: table,
                addresses: vec![recipient],
            }],
            blockhash,
        )
        .unwrap();
        let tx = VersionedTransaction::try_new(VersionedMessage::V0(message), &[&payer]).unwrap();

        let simulation = setup
            .rpc
            .simulate_transaction(
                Some(setup.context),
                bs58::encode(bincode::serialize(&tx).unwrap()).into_string(),
                Some(RpcSimulateTransactionConfig {
                    sig_verify: false,
                    ..Default::default()
                }),
            )
            .await
            .unwrap();

        // The recipient does not exist, so it costs nothing.
        let expected = 64 // payer, which holds no data
            + (64 + system_program_len) // invoked program
            + (64 + program_data.len()) // loader-v3 program ...
            + (64 + programdata_len) // ... and its programdata
            + 8248; // the lookup table
        assert_eq!(
            simulation.value.loaded_accounts_data_size,
            Some(expected as u32)
        );
    }

    #[test_case(TransactionVersion::Legacy(Legacy::Legacy) ; "Legacy transactions")]
    #[test_case(TransactionVersion::Number(0) ; "V0 transactions")]
    #[test_case(TransactionVersion::Number(1) ; "V1 transactions")]
    #[tokio::test(flavor = "multi_thread")]
    async fn test_simulate_transaction_replace_recent_blockhash(version: TransactionVersion) {
        let payer = Keypair::new();
        let pk = Pubkey::new_unique();
        let lamports = LAMPORTS_PER_SOL;
        let setup = TestSetup::new_with_serial_vm_executor(SurfpoolFullRpc);
        let recent_blockhash = setup
            .context
            .svm_locker
            .with_svm_reader(|svm_reader| svm_reader.latest_blockhash());
        let latest = setup
            .rpc
            .get_latest_blockhash(
                Some(setup.context.clone()),
                Some(RpcContextConfig {
                    commitment: Some(CommitmentConfig::processed()),
                    min_context_slot: None,
                }),
            )
            .unwrap()
            .value;
        let bad_blockhash = Hash::new_unique();

        let _ = setup
            .rpc
            .request_airdrop(
                Some(setup.context.clone()),
                payer.pubkey().to_string(),
                2 * lamports,
                None,
            )
            .unwrap();

        let mut tx = match version {
            TransactionVersion::Legacy(_) => build_legacy_transaction(
                &payer.pubkey(),
                &[&payer.insecure_clone()],
                &[system_instruction::transfer(&payer.pubkey(), &pk, lamports)],
                &recent_blockhash,
            ),
            TransactionVersion::Number(0) => build_v0_transaction(
                &payer.pubkey(),
                &[&payer.insecure_clone()],
                &[system_instruction::transfer(&payer.pubkey(), &pk, lamports)],
                &recent_blockhash,
            ),
            TransactionVersion::Number(1) => build_v1_transaction(
                &payer.pubkey(),
                &[&payer.insecure_clone()],
                &[system_instruction::transfer(&payer.pubkey(), &pk, lamports)],
                &recent_blockhash,
            ),
            _ => unimplemented!(),
        };
        tx.message.set_recent_blockhash(bad_blockhash);

        let invalid_config = RpcSimulateTransactionConfig {
            sig_verify: true,
            replace_recent_blockhash: true,
            commitment: Some(CommitmentConfig::finalized()),
            encoding: None,
            accounts: Some(RpcSimulateTransactionAccountsConfig {
                encoding: None,
                addresses: vec![pk.to_string()],
            }),
            min_context_slot: None,
            inner_instructions: false,
        };
        let err = setup
            .rpc
            .simulate_transaction(
                Some(setup.context.clone()),
                bs58::encode(bincode::serialize(&tx).unwrap()).into_string(),
                Some(invalid_config.clone()),
            )
            .await
            .unwrap_err();

        assert_eq!(
            err.message, "sigVerify may not be used with replaceRecentBlockhash",
            "sigVerify should not be allowed to be used with replaceRecentBlockhash"
        );

        let mut valid_config = invalid_config;
        valid_config.sig_verify = false;
        let simulation_res = setup
            .rpc
            .simulate_transaction(
                Some(setup.context),
                bs58::encode(wincode::serialize(&tx).unwrap()).into_string(),
                Some(valid_config),
            )
            .await
            .unwrap();

        assert_eq!(
            simulation_res.value.err, None,
            "Unexpected simulation error"
        );
        // As on a validator, the replacement is valid for exactly as long as `getLatestBlockhash`
        // says the same blockhash is.
        assert_eq!(
            simulation_res.value.replacement_blockhash,
            Some(latest),
            "Replacement blockhash should be the latest blockhash"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_get_block() {
        let setup = TestSetup::new(SurfpoolFullRpc);

        let res = setup
            .rpc
            .get_block(Some(setup.context), INITIAL_SLOT, None)
            .await
            .unwrap();

        // With sparse block storage, empty blocks are reconstructed on-the-fly
        assert!(res.is_some(), "Empty blocks should be reconstructed");
        let block = res.unwrap();
        assert!(
            block.signatures.is_none() || block.signatures.as_ref().unwrap().is_empty(),
            "Reconstructed empty block should have no signatures"
        );

        // blockTime must be unix SECONDS (the header stores seconds since #428; a
        // stale ms->s division here once returned seconds/1000 — ~1000x off, which
        // this window catches without wall-clock flakiness).
        let block_time = block.block_time.expect("block has a blockTime");
        let now = chrono::Utc::now().timestamp();
        assert!(
            (now - block_time).abs() < 600,
            "getBlock blockTime must be unix seconds: got {block_time}, now {now}"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_get_block_time() {
        let setup = TestSetup::new(SurfpoolFullRpc);

        let res = setup
            .rpc
            .get_block_time(Some(setup.context), INITIAL_SLOT)
            .await
            .unwrap();

        // With sparse block storage, block time is calculated for any slot within range
        assert!(
            res.is_some(),
            "Block time should be calculated for valid slots"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_get_block_respects_confirmed_commitment_visibility() {
        let setup = TestSetup::new(SurfpoolFullRpc);

        setup.context.svm_locker.with_svm_writer(|svm_writer| {
            svm_writer.latest_epoch_info.absolute_slot = 10;
        });

        let res = setup
            .rpc
            .get_block(
                Some(setup.context),
                10,
                Some(RpcEncodingConfigWrapper::Current(Some(RpcBlockConfig {
                    commitment: Some(CommitmentConfig::confirmed()),
                    ..RpcBlockConfig::default()
                }))),
            )
            .await
            .unwrap();

        assert!(
            res.is_none(),
            "A confirmed getBlock request should not expose a slot newer than the confirmed slot"
        );
    }

    #[test_case(TransactionVersion::Legacy(Legacy::Legacy) ; "Legacy transactions")]
    #[test_case(TransactionVersion::Number(0) ; "V0 transactions")]
    #[test_case(TransactionVersion::Number(1) ; "V1 transactions")]
    #[tokio::test(flavor = "multi_thread")]
    async fn test_get_transaction(version: TransactionVersion) {
        let payer = Keypair::new();
        let pk = Pubkey::new_unique();
        let lamports = LAMPORTS_PER_SOL;
        let mut setup = TestSetup::new_with_serial_vm_executor(SurfpoolFullRpc);
        let recent_blockhash = setup
            .context
            .svm_locker
            .with_svm_reader(|svm_reader| svm_reader.latest_blockhash());

        let _ = setup
            .rpc
            .request_airdrop(
                Some(setup.context.clone()),
                payer.pubkey().to_string(),
                2 * lamports,
                None,
            )
            .unwrap();

        let tx = match version {
            TransactionVersion::Legacy(_) => build_legacy_transaction(
                &payer.pubkey(),
                &[&payer.insecure_clone()],
                &[system_instruction::transfer(&payer.pubkey(), &pk, lamports)],
                &recent_blockhash,
            ),
            TransactionVersion::Number(0) => build_v0_transaction(
                &payer.pubkey(),
                &[&payer.insecure_clone()],
                &[system_instruction::transfer(&payer.pubkey(), &pk, lamports)],
                &recent_blockhash,
            ),
            TransactionVersion::Number(1) => build_v1_transaction(
                &payer.pubkey(),
                &[&payer.insecure_clone()],
                &[system_instruction::transfer(&payer.pubkey(), &pk, lamports)],
                &recent_blockhash,
            ),
            _ => unimplemented!(),
        };

        setup.process_txs(vec![tx.clone()]).await;
        // Confirm the block so it is stored — getTransaction sources blockTime
        // from the stored BlockHeader (null while the block is unconfirmed).
        setup
            .context
            .svm_locker
            .confirm_current_block(&None)
            .await
            .unwrap();

        let res = setup
            .rpc
            .get_transaction(
                Some(setup.context.clone()),
                tx.signatures[0].to_string(),
                Some(RpcEncodingConfigWrapper::Current(Some(
                    get_default_transaction_config(),
                ))),
            )
            .await
            .unwrap()
            .unwrap();

        let instructions = tx
            .message
            .instructions()
            .iter()
            .map(|ix| UiCompiledInstruction::from(ix, Some(1)))
            .collect();

        assert_eq!(
            res,
            EncodedConfirmedTransactionWithStatusMeta {
                slot: 123,
                transaction: EncodedTransactionWithStatusMeta {
                    transaction: EncodedTransaction::Json(UiTransaction {
                        signatures: vec![tx.signatures[0].to_string()],
                        message: UiMessage::Raw(UiRawMessage {
                            header: MessageHeader {
                                num_required_signatures: 1,
                                num_readonly_signed_accounts: 0,
                                num_readonly_unsigned_accounts: 1
                            },
                            account_keys: vec![
                                payer.pubkey().to_string(),
                                pk.to_string(),
                                system_program::id().to_string()
                            ],
                            recent_blockhash: recent_blockhash.to_string(),
                            instructions,
                            address_table_lookups: match tx.message {
                                VersionedMessage::Legacy(_) => None,
                                VersionedMessage::V0(_) => Some(vec![]),
                                VersionedMessage::V1(_) => None,
                            },
                            transaction_config: match tx.message {
                                VersionedMessage::Legacy(_) | VersionedMessage::V0(_) => None,
                                VersionedMessage::V1(_) => Some(UiTransactionConfig {
                                    priority_fee: None,
                                    compute_unit_limit: Some(20_000),
                                    loaded_accounts_data_size_limit: Some(20_000),
                                    heap_size: None
                                }),
                            },
                        })
                    }),
                    meta: res.transaction.clone().meta, // Using the same values to avoid reintroducing processing logic errors
                    version: Some(version)
                },
                block_time: res.block_time, // Using the same values to avoid flakyness
                transaction_index: None,
            }
        );

        // blockTime must be unix SECONDS and agree with the getBlockTime surface
        // (the #401/#428 unit regression made getTransaction return seconds/1000
        // while getBlockTime was correct; the self-comparison above couldn't catch
        // it). The 600s window never flakes yet is ~6 orders of magnitude tighter
        // than a unit error.
        let block_time = res.block_time.expect("executed tx has a blockTime");
        let now = chrono::Utc::now().timestamp();
        assert!(
            (now - block_time).abs() < 600,
            "getTransaction blockTime must be unix seconds: got {block_time}, now {now}"
        );
        let via_get_block_time = setup
            .rpc
            .get_block_time(Some(setup.context.clone()), res.slot)
            .await
            .unwrap()
            .expect("getBlockTime for the tx's slot");
        assert_eq!(
            block_time, via_get_block_time,
            "getTransaction and getBlockTime must report the same blockTime"
        );
    }

    /// The first available block is the lowest slot `getBlock` serves. A block stored at a later
    /// slot must not move it: the slots before that block are empty, not purged.
    #[tokio::test(flavor = "multi_thread")]
    async fn test_get_first_available_block() {
        let setup = TestSetup::new(SurfpoolFullRpc);
        insert_test_blocks(&setup, vec![100]);

        let first = setup
            .rpc
            .get_first_available_block(Some(setup.context.clone()))
            .await
            .unwrap();
        let block_at = |slot| setup.rpc.get_block(Some(setup.context.clone()), slot, None);

        assert_eq!(
            (
                block_at(first).await.map(|block| block.is_some()),
                block_at(first - 1).await.map(|block| block.is_some()),
            ),
            (Ok(true), Err(SurfpoolError::slot_too_old(first - 1).into()))
        );
    }

    /// Answers every request with its slot, recording which method was asked.
    struct FirstAvailableBlockIs(Slot, Arc<Mutex<Vec<RpcRequest>>>);

    #[async_trait]
    impl RpcSender for FirstAvailableBlockIs {
        async fn send(
            &self,
            request: RpcRequest,
            _params: serde_json::Value,
        ) -> ClientResult<serde_json::Value> {
            self.1.lock().unwrap().push(request);
            Ok(serde_json::json!(self.0))
        }

        fn get_transport_stats(&self) -> RpcTransportStats {
            RpcTransportStats::default()
        }

        fn url(&self) -> String {
            "http://first-available-block.example".to_string()
        }
    }

    /// `getBlock` forwards the slots before the fork to the datasource and serves the rest itself,
    /// so the first available block is the lower of the datasource's and the first local slot.
    #[tokio::test(flavor = "multi_thread")]
    async fn test_get_first_available_block_from_the_datasource() {
        let first_local_slot = TestSetup::new(SurfpoolFullRpc)
            .context
            .svm_locker
            .get_first_local_slot()
            .unwrap();

        // Before the fork, and pruned past it.
        for (datasource_first, expected) in [(7, 7), (1_000, first_local_slot)] {
            let requests = Arc::new(Mutex::new(vec![]));
            let mut setup = TestSetup::new(SurfpoolFullRpc);
            setup.context.remote_rpc_client = Some(SurfnetRemoteClient {
                client: RpcClient::new_sender(
                    FirstAvailableBlockIs(datasource_first, Arc::clone(&requests)),
                    RpcClientConfig::default(),
                )
                .into(),
            });

            let first = setup
                .rpc
                .get_first_available_block(Some(setup.context))
                .await;

            assert_eq!(
                (first, requests.lock().unwrap().clone()),
                (Ok(expected), vec![RpcRequest::GetFirstAvailableBlock])
            );
        }
    }

    #[test]
    fn test_get_latest_blockhash() {
        let setup = TestSetup::new_with_features(
            SurfpoolFullRpc,
            surfpool_types::SvmFeatureConfig::new().enable(agave_feature_set::alpenglow::id()),
        );

        confirm_blocks(&setup, 1);

        // processed commitment
        {
            let commitment = CommitmentConfig::processed();
            let res = setup
                .rpc
                .get_latest_blockhash(
                    Some(setup.context.clone()),
                    Some(RpcContextConfig {
                        commitment: Some(commitment.clone()),
                        ..Default::default()
                    }),
                )
                .unwrap();
            let expected_blockhash = setup
                .context
                .svm_locker
                .get_latest_blockhash(&commitment)
                .unwrap();

            let current_block_height = setup.context.svm_locker.get_epoch_info().block_height;
            let expected_last_valid_block_height =
                current_block_height + MAX_RECENT_BLOCKHASHES_STANDARD as u64;

            assert_eq!(
                res.value.blockhash,
                expected_blockhash.to_string(),
                "Latest blockhash does not match expected value"
            );
            assert_eq!(
                res.value.last_valid_block_height, expected_last_valid_block_height,
                "Last valid block height does not match expected value"
            );
        }

        // confirmed commitment
        {
            let commitment = CommitmentConfig::confirmed();
            let res = setup
                .rpc
                .get_latest_blockhash(
                    Some(setup.context.clone()),
                    Some(RpcContextConfig {
                        commitment: Some(commitment.clone()),
                        ..Default::default()
                    }),
                )
                .unwrap();
            let expected_blockhash = setup
                .context
                .svm_locker
                .get_latest_blockhash(&commitment)
                .unwrap();

            let current_block_height = setup.context.svm_locker.get_epoch_info().block_height;
            let expected_last_valid_block_height =
                current_block_height + MAX_RECENT_BLOCKHASHES_STANDARD as u64;

            assert_eq!(
                res.value.blockhash,
                expected_blockhash.to_string(),
                "Latest blockhash does not match expected value"
            );
            assert_eq!(
                res.value.last_valid_block_height, expected_last_valid_block_height,
                "Last valid block height does not match expected value"
            );
        }

        // confirmed finalized
        {
            let commitment = CommitmentConfig::finalized();
            let res = setup
                .rpc
                .get_latest_blockhash(
                    Some(setup.context.clone()),
                    Some(RpcContextConfig {
                        commitment: Some(commitment.clone()),
                        ..Default::default()
                    }),
                )
                .unwrap();
            let expected_blockhash = setup
                .context
                .svm_locker
                .get_latest_blockhash(&commitment)
                .unwrap();

            // Alpenglow exposes the same blockhash at confirmed and finalized.
            let current_block_height = setup.context.svm_locker.get_epoch_info().block_height;
            let expected_last_valid_block_height =
                current_block_height + MAX_RECENT_BLOCKHASHES_STANDARD as u64;

            assert_eq!(
                res.value.blockhash,
                expected_blockhash.to_string(),
                "Latest blockhash does not match expected value"
            );
            assert_eq!(
                res.value.last_valid_block_height, expected_last_valid_block_height,
                "Last valid block height does not match expected value"
            );
        }
    }

    #[test]
    fn test_get_latest_blockhash_finalized_trails_the_tip_across_empty_slots() {
        let setup = TestSetup::new_with_features(
            SurfpoolFullRpc,
            surfpool_types::SvmFeatureConfig::new().disable(agave_feature_set::alpenglow::id()),
        );
        let latest_blockhash = |commitment: CommitmentConfig| {
            setup
                .rpc
                .get_latest_blockhash(
                    Some(setup.context.clone()),
                    Some(RpcContextConfig {
                        commitment: Some(commitment),
                        ..Default::default()
                    }),
                )
                .unwrap()
                .value
                .blockhash
        };

        confirm_blocks(&setup, LEGACY_FINALIZATION_SLOT_THRESHOLD);
        let tip = latest_blockhash(CommitmentConfig::confirmed());

        // No transaction lands, so none of these slots is stored as a block.
        confirm_blocks(&setup, LEGACY_FINALIZATION_SLOT_THRESHOLD - 2);
        assert_ne!(latest_blockhash(CommitmentConfig::finalized()), tip);
        confirm_blocks(&setup, 1);
        assert_eq!(latest_blockhash(CommitmentConfig::finalized()), tip);
        assert_ne!(latest_blockhash(CommitmentConfig::confirmed()), tip);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_send_transaction_preflights_blockhash_at_preflight_commitment() {
        let payer = Keypair::new();
        let (mempool_tx, mempool_rx) = crossbeam_channel::unbounded();
        let mut setup = TestSetup::new_with_features(
            SurfpoolFullRpc,
            surfpool_types::SvmFeatureConfig::new().disable(agave_feature_set::alpenglow::id()),
        );
        setup.context.simnet_commands_tx = mempool_tx;
        confirm_blocks(&setup, LEGACY_FINALIZATION_SLOT_THRESHOLD);

        let confirmed_blockhash = setup
            .rpc
            .get_latest_blockhash(
                Some(setup.context.clone()),
                Some(RpcContextConfig {
                    commitment: Some(CommitmentConfig::confirmed()),
                    ..Default::default()
                }),
            )
            .unwrap()
            .value
            .blockhash
            .parse::<Hash>()
            .unwrap();
        let tx = build_v0_transaction(
            &payer.pubkey(),
            &[&payer.insecure_clone()],
            &[system_instruction::transfer(
                &payer.pubkey(),
                &Pubkey::new_unique(),
                LAMPORTS_PER_SOL,
            )],
            &confirmed_blockhash,
        );
        let encoded = bs58::encode(wincode::serialize(&tx).unwrap()).into_string();

        // An unset preflightCommitment is finalized, which cannot see a confirmed blockhash yet.
        let (setup_clone, encoded_clone) = (setup.clone(), encoded.clone());
        let rejected = hiro_system_kit::thread_named("send_tx_default_preflight")
            .spawn(move || {
                hiro_system_kit::nestable_block_on(setup_clone.rpc.send_transaction(
                    Some(setup_clone.context),
                    encoded_clone,
                    None,
                ))
            })
            .unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        while !rejected.is_finished() {
            assert!(
                std::time::Instant::now() < deadline,
                "sendTransaction should fail preflight instead of waiting on the mempool"
            );
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        let err = rejected.join().unwrap().unwrap_err();
        assert_eq!(err.code, jsonrpc_core::ErrorCode::ServerError(-32002));
        assert_eq!(
            err.message,
            "Transaction simulation failed: Blockhash not found"
        );
        assert!(
            mempool_rx.try_recv().is_err(),
            "a rejected transaction must not be enqueued"
        );

        let config = SurfpoolRpcSendTransactionConfig {
            base: RpcSendTransactionConfig {
                preflight_commitment: Some(CommitmentLevel::Confirmed),
                ..Default::default()
            },
            skip_sig_verify: None,
        };
        let setup_clone = setup.clone();
        let handle = hiro_system_kit::thread_named("send_tx_confirmed_preflight")
            .spawn(move || {
                hiro_system_kit::nestable_block_on(setup_clone.rpc.send_transaction(
                    Some(setup_clone.context),
                    encoded,
                    Some(config),
                ))
            })
            .unwrap();
        let Ok(SimnetCommand::ProcessTransaction(_, _, status_tx, _, _)) = mempool_rx.recv() else {
            panic!("the transaction should be enqueued");
        };
        status_tx
            .send(TransactionStatusEvent::Success(
                TransactionConfirmationStatus::Processed,
            ))
            .unwrap();
        assert_eq!(
            handle.join().unwrap().unwrap(),
            tx.signatures[0].to_string()
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_get_recent_prioritization_fees() {
        let (setup, mempool_rx) =
            TestSetup::new_with_serial_vm_executor_and_mempool(SurfpoolFullRpc);

        let recent_blockhash = setup
            .context
            .svm_locker
            .with_svm_reader(|svm_reader| svm_reader.latest_blockhash());

        let payer_1 = Keypair::new();
        let payer_2 = Keypair::new();
        let payer_3 = Keypair::new();
        let receiver_pubkey = Pubkey::new_unique();
        let random_pubkey = Pubkey::new_unique();

        // setup accounts
        {
            let _ = setup
                .rpc
                .request_airdrop(
                    Some(setup.context.clone()),
                    payer_1.pubkey().to_string(),
                    2 * LAMPORTS_PER_SOL,
                    None,
                )
                .unwrap();
            let _ = setup
                .rpc
                .request_airdrop(
                    Some(setup.context.clone()),
                    payer_2.pubkey().to_string(),
                    2 * LAMPORTS_PER_SOL,
                    None,
                )
                .unwrap();
            let _ = setup
                .rpc
                .request_airdrop(
                    Some(setup.context.clone()),
                    payer_3.pubkey().to_string(),
                    2 * LAMPORTS_PER_SOL,
                    None,
                )
                .unwrap();

            setup
                .context
                .svm_locker
                .confirm_current_block(&None)
                .await
                .unwrap();
        }

        // Send two priced transactions and one zero-priced transaction
        {
            let tx_1 = build_legacy_transaction(
                &payer_1.pubkey(),
                &[&payer_1.insecure_clone()],
                &[
                    system_instruction::transfer(
                        &payer_1.pubkey(),
                        &receiver_pubkey,
                        LAMPORTS_PER_SOL,
                    ),
                    ComputeBudgetInstruction::set_compute_unit_price(1000),
                ],
                &recent_blockhash,
            );
            let tx_2 = build_legacy_transaction(
                &payer_2.pubkey(),
                &[&payer_2.insecure_clone()],
                &[
                    system_instruction::transfer(
                        &payer_2.pubkey(),
                        &receiver_pubkey,
                        LAMPORTS_PER_SOL,
                    ),
                    ComputeBudgetInstruction::set_compute_unit_price(1002),
                ],
                &recent_blockhash,
            );

            let tx_3 = build_legacy_transaction(
                &payer_3.pubkey(),
                &[&payer_3.insecure_clone()],
                &[system_instruction::transfer(
                    &payer_3.pubkey(),
                    &receiver_pubkey,
                    LAMPORTS_PER_SOL,
                )],
                &recent_blockhash,
            );

            send_and_await_transaction(tx_1, setup.clone(), mempool_rx.clone())
                .await
                .join()
                .unwrap();

            send_and_await_transaction(tx_2, setup.clone(), mempool_rx.clone())
                .await
                .join()
                .unwrap();

            send_and_await_transaction(tx_3, setup.clone(), mempool_rx)
                .await
                .join()
                .unwrap();

            setup
                .context
                .svm_locker
                .confirm_current_block(&None)
                .await
                .unwrap();
        }

        // sending the get_recent_prioritization_fees request with an account
        // should return the fee required to write-lock that account in each slot
        let res = setup
            .rpc
            .get_recent_prioritization_fees(
                Some(setup.context.clone()),
                Some(vec![payer_1.pubkey().to_string()]),
            )
            .await
            .unwrap();
        assert_eq!(res.len(), 2);
        assert!(res[0].slot < res[1].slot);
        assert_eq!(res[0].prioritization_fee, 0);
        assert_eq!(res[1].prioritization_fee, 1000);

        let res = setup
            .rpc
            .get_recent_prioritization_fees(
                Some(setup.context.clone()),
                Some(vec![payer_2.pubkey().to_string()]),
            )
            .await
            .unwrap();
        assert_eq!(res.len(), 2);
        assert!(res[0].slot < res[1].slot);
        assert_eq!(res[0].prioritization_fee, 0);
        assert_eq!(res[1].prioritization_fee, 1002);

        let res = setup
            .rpc
            .get_recent_prioritization_fees(
                Some(setup.context.clone()),
                Some(vec![
                    payer_1.pubkey().to_string(),
                    payer_2.pubkey().to_string(),
                ]),
            )
            .await
            .unwrap();

        assert_eq!(res.len(), 2);
        assert_eq!(res[0].prioritization_fee, 0);
        assert_eq!(res[1].prioritization_fee, 1002);

        let res = setup
            .rpc
            .get_recent_prioritization_fees(
                Some(setup.context.clone()),
                Some(vec![payer_3.pubkey().to_string()]),
            )
            .await
            .unwrap();

        assert_eq!(res.len(), 2);
        assert_eq!(res[0].prioritization_fee, 0);
        assert_eq!(res[1].prioritization_fee, 0);

        let res = setup
            .rpc
            .get_recent_prioritization_fees(
                Some(setup.context.clone()),
                Some(vec![compute_budget::id().to_string()]),
            )
            .await
            .unwrap();

        assert_eq!(res.len(), 2);
        assert_eq!(res[0].prioritization_fee, 0);
        assert_eq!(res[1].prioritization_fee, 0);

        // sending the get_recent_prioritization_fees request without an account
        // should return the minimum prioritization fee for each slot
        let res = setup
            .rpc
            .get_recent_prioritization_fees(Some(setup.context.clone()), None)
            .await
            .unwrap();

        assert_eq!(res.len(), 2);
        assert!(res[0].slot < res[1].slot);
        assert_eq!(res[0].prioritization_fee, 0);
        assert_eq!(res[1].prioritization_fee, 0);

        // sending the get_recent_prioritization_fees request with some random account
        // should fall back to each slot's minimum fee
        let res = setup
            .rpc
            .get_recent_prioritization_fees(
                Some(setup.context.clone()),
                Some(vec![random_pubkey.to_string()]),
            )
            .await
            .unwrap();
        assert_eq!(res.len(), 2);
        assert_eq!(res[0].prioritization_fee, 0);
        assert_eq!(res[1].prioritization_fee, 0);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_get_recent_prioritization_fees_with_address_lookup_table() {
        use solana_address_lookup_table_interface::state::{AddressLookupTable, LookupTableMeta};

        let (setup, mempool_rx) =
            TestSetup::new_with_serial_vm_executor_and_mempool(SurfpoolFullRpc);

        let priced_payer = Keypair::new();
        let zero_payer = Keypair::new();

        let writable_address = Pubkey::new_unique();
        let readonly_address = Pubkey::new_unique();
        let zero_receiver = Pubkey::new_unique();
        let lookup_key = Pubkey::new_unique();

        // Fund both payers before processing the test transactions.
        for payer in [&priced_payer, &zero_payer] {
            setup
                .rpc
                .request_airdrop(
                    Some(setup.context.clone()),
                    payer.pubkey().to_string(),
                    2 * LAMPORTS_PER_SOL,
                    None,
                )
                .unwrap();
        }

        setup
            .context
            .svm_locker
            .confirm_current_block(&None)
            .await
            .unwrap();

        // Install a genuine serialized ALT account in the local SVM.
        let lookup_addresses = vec![writable_address, readonly_address];

        let lookup_table_data = AddressLookupTable {
            meta: LookupTableMeta {
                authority: Some(priced_payer.pubkey()),
                ..Default::default()
            },
            addresses: lookup_addresses.clone().into(),
        };

        setup.context.svm_locker.with_svm_writer(|svm| {
            svm.set_account(
                &lookup_key,
                Account {
                    lamports: LAMPORTS_PER_SOL,
                    data: lookup_table_data.serialize_for_tests().unwrap(),
                    owner: solana_address_lookup_table_interface::program::id(),
                    executable: false,
                    rent_epoch: 0,
                },
            )
            .unwrap();
        });

        let recent_blockhash = setup
            .context
            .svm_locker
            .with_svm_reader(|svm| svm.latest_blockhash());

        // Transfer destination is writable. The additional account is readonly.
        let mut transfer_ix = system_instruction::transfer(
            &priced_payer.pubkey(),
            &writable_address,
            LAMPORTS_PER_SOL,
        );
        transfer_ix
            .accounts
            .push(AccountMeta::new_readonly(readonly_address, false));

        let instructions = [
            ComputeBudgetInstruction::set_compute_unit_price(1_500),
            transfer_ix,
        ];

        let lookup_table = AddressLookupTableAccount {
            key: lookup_key,
            addresses: lookup_addresses,
        };

        let message = V0Message::try_compile(
            &priced_payer.pubkey(),
            &instructions,
            &[lookup_table],
            recent_blockhash,
        )
        .unwrap();

        // These assertions ensure the test truly exercises BOTH loaded types.
        assert_eq!(message.address_table_lookups.len(), 1);

        assert_eq!(message.address_table_lookups[0].writable_indexes, vec![0]);
        assert_eq!(message.address_table_lookups[0].readonly_indexes, vec![1]);

        let priced_tx =
            VersionedTransaction::try_new(VersionedMessage::V0(message), &[&priced_payer]).unwrap();

        // A separate zero-priced transaction establishes a global minimum
        // without writing to the ALT-loaded writable address.
        let zero_tx = build_legacy_transaction(
            &zero_payer.pubkey(),
            &[&zero_payer],
            &[system_instruction::transfer(
                &zero_payer.pubkey(),
                &zero_receiver,
                1_000_000,
            )],
            &recent_blockhash,
        );

        send_and_await_transaction(priced_tx, setup.clone(), mempool_rx.clone())
            .await
            .join()
            .unwrap();

        send_and_await_transaction(zero_tx, setup.clone(), mempool_rx)
            .await
            .join()
            .unwrap();

        setup
            .context
            .svm_locker
            .confirm_current_block(&None)
            .await
            .unwrap();

        // Writable ALT account must retain its own fee minimum.
        let writable_fees = setup
            .rpc
            .get_recent_prioritization_fees(
                Some(setup.context.clone()),
                Some(vec![writable_address.to_string()]),
            )
            .await
            .unwrap();

        assert_eq!(writable_fees.len(), 2);
        assert!(writable_fees[0].slot < writable_fees[1].slot);
        assert_eq!(writable_fees[0].prioritization_fee, 0);
        assert_eq!(writable_fees[1].prioritization_fee, 1_500);

        // Readonly ALT account must fall back to the slot minimum.
        let readonly_fees = setup
            .rpc
            .get_recent_prioritization_fees(
                Some(setup.context.clone()),
                Some(vec![readonly_address.to_string()]),
            )
            .await
            .unwrap();

        assert_eq!(readonly_fees.len(), 2);
        assert_eq!(readonly_fees[0].prioritization_fee, 0);
        assert_eq!(readonly_fees[1].prioritization_fee, 0);

        // Unfiltered queries must return one entry per slot.
        let unfiltered_fees = setup
            .rpc
            .get_recent_prioritization_fees(Some(setup.context.clone()), None)
            .await
            .unwrap();

        assert_eq!(unfiltered_fees.len(), 2);
        assert!(unfiltered_fees[0].slot < unfiltered_fees[1].slot);
        assert_eq!(unfiltered_fees[0].prioritization_fee, 0);
        assert_eq!(unfiltered_fees[1].prioritization_fee, 0);
    }

    /// Airdrops to a payer, then lands one successful and one failed transfer in a
    /// confirmed block. Returns the airdrop, success and failure signatures and the slot.
    async fn confirmed_transfers(
        setup: &mut TestSetup<SurfpoolFullRpc>,
    ) -> (Signature, Signature, Signature, Slot) {
        let payer = Keypair::new();
        let airdrop = setup
            .rpc
            .request_airdrop(
                Some(setup.context.clone()),
                payer.pubkey().to_string(),
                2 * LAMPORTS_PER_SOL,
                None,
            )
            .unwrap();
        let blockhash = setup
            .context
            .svm_locker
            .with_svm_reader(|svm_reader| svm_reader.latest_blockhash());
        let transfer = |lamports| {
            build_legacy_transaction(
                &payer.pubkey(),
                &[&payer.insecure_clone()],
                &[system_instruction::transfer(
                    &payer.pubkey(),
                    &Pubkey::new_unique(),
                    lamports,
                )],
                &blockhash,
            )
        };
        let ok = transfer(LAMPORTS_PER_SOL);
        let failed = transfer(10 * LAMPORTS_PER_SOL);
        setup.process_txs(vec![ok.clone(), failed.clone()]).await;
        setup
            .context
            .svm_locker
            .confirm_current_block(&None)
            .await
            .unwrap();
        let slot = setup.context.svm_locker.with_svm_reader(|svm_reader| {
            svm_reader
                .transactions
                .get(&ok.signatures[0].to_string())
                .unwrap()
                .unwrap()
                .expect_processed()
                .0
                .slot
        });
        (
            Signature::from_str(&airdrop).unwrap(),
            ok.signatures[0],
            failed.signatures[0],
            slot,
        )
    }

    fn is_json_raw(tx: &EncodedTransactionWithStatusMeta) -> bool {
        matches!(
            &tx.transaction,
            EncodedTransaction::Json(UiTransaction {
                message: UiMessage::Raw(_),
                ..
            })
        )
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_get_block_defaults_to_json_encoding() {
        let mut setup = TestSetup::new_with_serial_vm_executor(SurfpoolFullRpc);
        let (_, _, _, slot) = confirmed_transfers(&mut setup).await;

        let block = setup
            .rpc
            .get_block(
                Some(setup.context),
                slot,
                Some(RpcEncodingConfigWrapper::Current(Some(RpcBlockConfig {
                    commitment: Some(CommitmentConfig::confirmed()),
                    max_supported_transaction_version: Some(0),
                    ..RpcBlockConfig::default()
                }))),
            )
            .await
            .unwrap()
            .unwrap();

        let txs = block.transactions.unwrap();
        assert!(!txs.is_empty());
        assert!(txs.iter().all(is_json_raw), "{txs:?}");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_get_transaction_local_defaults_to_json_encoding() {
        let mut setup = TestSetup::new_with_serial_vm_executor(SurfpoolFullRpc);
        let (_, ok, _, _) = confirmed_transfers(&mut setup).await;

        let result = setup
            .context
            .svm_locker
            .get_transaction_local(&ok, &RpcTransactionConfig::default())
            .unwrap();

        let GetTransactionResult::FoundTransaction(_, tx, _) = result else {
            panic!("transaction not found");
        };
        assert!(is_json_raw(&tx.transaction), "{tx:?}");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_stored_transactions_omit_empty_return_data() {
        let mut setup = TestSetup::new_with_serial_vm_executor(SurfpoolFullRpc);
        let (airdrop, ok, failed, _) = confirmed_transfers(&mut setup).await;

        for signature in [airdrop, ok, failed] {
            let tx = setup
                .rpc
                .get_transaction(
                    Some(setup.context.clone()),
                    signature.to_string(),
                    Some(RpcEncodingConfigWrapper::Current(Some(
                        get_default_transaction_config(),
                    ))),
                )
                .await
                .unwrap()
                .unwrap();
            let meta = tx.transaction.meta.unwrap();
            assert_eq!(meta.return_data, OptionSerializer::Skip, "{signature}");
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_get_block_transaction_details_and_rewards() {
        let mut setup = TestSetup::new_with_serial_vm_executor(SurfpoolFullRpc);
        let (_, ok, failed, slot) = confirmed_transfers(&mut setup).await;

        let get_block = |transaction_details, rewards| {
            setup.rpc.get_block(
                Some(setup.context.clone()),
                slot,
                Some(RpcEncodingConfigWrapper::Current(Some(RpcBlockConfig {
                    transaction_details: Some(transaction_details),
                    rewards,
                    max_supported_transaction_version: Some(0),
                    commitment: Some(CommitmentConfig::confirmed()),
                    ..RpcBlockConfig::default()
                }))),
            )
        };

        let full = get_block(TransactionDetails::Full, None)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(full.rewards, Some(vec![]));
        assert_eq!(full.signatures, None);
        let full_signatures: Vec<String> = full
            .transactions
            .unwrap()
            .into_iter()
            .map(|tx| match tx.transaction {
                EncodedTransaction::Json(tx) => tx.signatures[0].clone(),
                other => panic!("{other:?}"),
            })
            .collect();
        assert!(full_signatures.contains(&ok.to_string()));
        assert!(full_signatures.contains(&failed.to_string()));

        let signatures = get_block(TransactionDetails::Signatures, None)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(signatures.transactions, None);
        assert_eq!(signatures.signatures, Some(full_signatures.clone()));

        let accounts = get_block(TransactionDetails::Accounts, None)
            .await
            .unwrap()
            .unwrap();
        let accounts = accounts.transactions.unwrap();
        assert_eq!(accounts.len(), full_signatures.len());
        assert!(
            accounts
                .iter()
                .all(|tx| matches!(tx.transaction, EncodedTransaction::Accounts(_)))
        );

        let none = get_block(TransactionDetails::None, None)
            .await
            .unwrap()
            .unwrap();
        assert_eq!((none.transactions, none.signatures), (None, None));

        let no_rewards = get_block(TransactionDetails::Full, Some(false))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(no_rewards.rewards, None);
        assert!(
            no_rewards
                .transactions
                .unwrap()
                .iter()
                .all(|tx| { tx.meta.as_ref().unwrap().rewards == OptionSerializer::None })
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_get_block_signatures_come_from_block_header() {
        let setup = TestSetup::new(SurfpoolFullRpc);
        insert_test_blocks(&setup, 100..=110);
        // A header signature with no stored transaction record.
        let signature = Signature::new_unique();
        setup.context.svm_locker.with_svm_writer(|svm_writer| {
            let mut header = svm_writer.blocks.get(&100).unwrap().unwrap();
            header.signatures = vec![signature];
            svm_writer.blocks.store(100, header).unwrap();
        });

        let block = setup
            .rpc
            .get_block(
                Some(setup.context.clone()),
                100,
                Some(RpcEncodingConfigWrapper::Current(Some(RpcBlockConfig {
                    transaction_details: Some(TransactionDetails::Signatures),
                    commitment: Some(CommitmentConfig::confirmed()),
                    ..RpcBlockConfig::default()
                }))),
            )
            .await
            .unwrap()
            .unwrap();
        assert_eq!(block.transactions, None);
        assert_eq!(block.signatures, Some(vec![signature.to_string()]));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_get_blocks_with_limit() {
        let setup = TestSetup::new(SurfpoolFullRpc);

        insert_test_blocks(&setup, 100..=110);

        let result = setup
            .rpc
            .get_blocks_with_limit(Some(setup.context.clone()), 100, 5, None)
            .await
            .unwrap();

        assert_eq!(result, vec![100, 101, 102, 103, 104]);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_get_blocks_with_limit_exceeds_available() {
        let setup = TestSetup::new(SurfpoolFullRpc);

        insert_test_blocks(&setup, 100..=102);

        let result = setup
            .rpc
            .get_blocks_with_limit(Some(setup.context.clone()), 100, 10, None)
            .await
            .unwrap();

        assert_eq!(result, vec![100, 101, 102]);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_get_blocks_with_limit_commitment_levels() {
        let setup = TestSetup::new_with_features(
            SurfpoolFullRpc,
            surfpool_types::SvmFeatureConfig::new().enable(agave_feature_set::alpenglow::id()),
        );

        insert_test_blocks(&setup, 80..=120);

        // Test processed commitment (latest = 120)
        let processed_result = setup
            .rpc
            .get_blocks_with_limit(
                Some(setup.context.clone()),
                115,
                10,
                Some(RpcContextConfig {
                    commitment: Some(CommitmentConfig {
                        commitment: CommitmentLevel::Processed,
                    }),
                    min_context_slot: None,
                }),
            )
            .await
            .unwrap();
        assert_eq!(processed_result, vec![115, 116, 117, 118, 119, 120]);

        // Test confirmed commitment (latest = 119)
        let confirmed_result = setup
            .rpc
            .get_blocks_with_limit(
                Some(setup.context.clone()),
                115,
                10,
                Some(RpcContextConfig {
                    commitment: Some(CommitmentConfig {
                        commitment: CommitmentLevel::Confirmed,
                    }),
                    min_context_slot: None,
                }),
            )
            .await
            .unwrap();
        assert_eq!(confirmed_result, vec![115, 116, 117, 118, 119]);

        // Alpenglow finalized commitment has the same latest slot as confirmed.
        let finalized_result = setup
            .rpc
            .get_blocks_with_limit(
                Some(setup.context.clone()),
                85,
                10,
                Some(RpcContextConfig {
                    commitment: Some(CommitmentConfig {
                        commitment: CommitmentLevel::Finalized,
                    }),
                    min_context_slot: None,
                }),
            )
            .await
            .unwrap();
        assert_eq!(finalized_result, (85..95).collect::<Vec<_>>());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_get_blocks_with_limit_sparse_blocks() {
        let setup = TestSetup::new(SurfpoolFullRpc);

        insert_test_blocks(
            &setup,
            vec![100, 103, 105, 107, 109, 112, 115, 118, 120, 122],
        );

        let result = setup
            .rpc
            .get_blocks_with_limit(Some(setup.context.clone()), 100, 6, None)
            .await
            .unwrap();

        // With sparse block storage, all slots in range are returned (empty blocks are reconstructed)
        assert_eq!(result, vec![100, 101, 102, 103, 104, 105]);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_get_blocks_with_limit_empty_result() {
        let setup = TestSetup::new(SurfpoolFullRpc);

        {
            let mut svm_writer = setup.context.svm_locker.0.write().await;
            svm_writer.latest_epoch_info.absolute_slot = 100;
            // no blocks added - empty blockchain state (but empty blocks can be reconstructed)
        }

        // request blocks starting at slot 50 with limit 10
        let result = setup
            .rpc
            .get_blocks_with_limit(Some(setup.context.clone()), 50, 10, None)
            .await
            .unwrap();

        // With sparse block storage, empty blocks within the valid slot range are returned
        let expected: Vec<Slot> = (50..60).collect();
        assert_eq!(result, expected);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_get_blocks_with_limit_large_limit() {
        let setup = TestSetup::new(SurfpoolFullRpc);

        insert_test_blocks(&setup, INITIAL_SLOT..1000 + INITIAL_SLOT);

        let result = setup
            .rpc
            .get_blocks_with_limit(Some(setup.context.clone()), INITIAL_SLOT, 1000, None)
            .await
            .unwrap();

        assert_eq!(result.len(), 1000);
        assert_eq!(result[0], INITIAL_SLOT);
        assert_eq!(result[999], 999 + INITIAL_SLOT);

        for i in 1..result.len() {
            assert!(
                result[i] > result[i - 1],
                "Results should be in ascending order"
            );
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_get_blocks_basic() {
        // basic functionality with explicit start and end slots
        let setup = TestSetup::new(SurfpoolFullRpc);

        insert_test_blocks(&setup, 100..=102);

        setup.context.svm_locker.with_svm_writer(|svm_writer| {
            svm_writer.latest_epoch_info.absolute_slot = 150;
        });

        let result = setup
            .rpc
            .get_blocks(
                Some(setup.context.clone()),
                100,
                Some(RpcBlocksConfigWrapper::EndSlotOnly(Some(102))),
                None,
            )
            .await
            .unwrap();

        assert_eq!(result, vec![100, 101, 102]);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_get_blocks_clamps_end_slot_before_checking_range() {
        // Agave clamps the end slot to the latest slot before it checks the range.
        let setup = TestSetup::new(SurfpoolFullRpc);
        setup.context.svm_locker.with_svm_writer(|svm_writer| {
            svm_writer.latest_epoch_info.absolute_slot = 150;
        });

        let result = setup
            .rpc
            .get_blocks(
                Some(setup.context.clone()),
                100,
                Some(RpcBlocksConfigWrapper::EndSlotOnly(Some(1_000_000))),
                None,
            )
            .await
            .unwrap();

        assert_eq!(result.last(), Some(&150));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_get_blocks_no_end_slot_caps_range() {
        // Without an end slot, Agave returns at most the maximum range.
        let setup = TestSetup::new(SurfpoolFullRpc);
        setup.context.svm_locker.with_svm_writer(|svm_writer| {
            svm_writer.latest_epoch_info.absolute_slot = 600_100;
        });

        let result = setup
            .rpc
            .get_blocks(Some(setup.context.clone()), 100, None, None)
            .await
            .unwrap();

        assert_eq!(result.first(), Some(&100));
        assert_eq!(result.last(), Some(&500_100));
        assert_eq!(result.len(), 500_001);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_get_blocks_no_end_slot() {
        let setup = TestSetup::new(SurfpoolFullRpc);

        insert_test_blocks(&setup, 100..=105);

        // test without end slot - should return up to committed latest
        let result = setup
            .rpc
            .get_blocks(
                Some(setup.context.clone()),
                100,
                None,
                Some(RpcContextConfig {
                    commitment: Some(CommitmentConfig {
                        commitment: CommitmentLevel::Confirmed,
                    }),
                    min_context_slot: None,
                }),
            )
            .await
            .unwrap();

        // with confirmed commitment, latest should be 105 - 1 = 104
        assert_eq!(result, vec![100, 101, 102, 103, 104]);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_get_blocks_commitment_levels() {
        let setup = TestSetup::new_with_features(
            SurfpoolFullRpc,
            surfpool_types::SvmFeatureConfig::new().enable(agave_feature_set::alpenglow::id()),
        );

        insert_test_blocks(&setup, 50..=100);

        // processed commitment -> latest = 100
        let processed_result = setup
            .rpc
            .get_blocks(
                Some(setup.context.clone()),
                95,
                None,
                Some(RpcContextConfig {
                    commitment: Some(CommitmentConfig {
                        commitment: CommitmentLevel::Processed,
                    }),
                    min_context_slot: None,
                }),
            )
            .await
            .unwrap();
        assert_eq!(processed_result, vec![95, 96, 97, 98, 99, 100]);

        // confirmed commitment -> latest = 99
        let confirmed_result = setup
            .rpc
            .get_blocks(
                Some(setup.context.clone()),
                95,
                None,
                Some(RpcContextConfig {
                    commitment: Some(CommitmentConfig {
                        commitment: CommitmentLevel::Confirmed,
                    }),
                    min_context_slot: None,
                }),
            )
            .await
            .unwrap();
        assert_eq!(confirmed_result, vec![95, 96, 97, 98, 99]);

        // Alpenglow finalized commitment -> latest = 99
        let finalized_result = setup
            .rpc
            .get_blocks(
                Some(setup.context.clone()),
                65,
                None,
                Some(RpcContextConfig {
                    commitment: Some(CommitmentConfig {
                        commitment: CommitmentLevel::Finalized,
                    }),
                    min_context_slot: None,
                }),
            )
            .await
            .unwrap();
        assert_eq!(finalized_result, (65..=99).collect::<Vec<_>>());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_get_blocks_config_in_place_of_end_slot() {
        let setup = TestSetup::new_with_features(
            SurfpoolFullRpc,
            surfpool_types::SvmFeatureConfig::new().enable(agave_feature_set::alpenglow::id()),
        );

        insert_test_blocks(&setup, 50..=100);

        // `[start_slot, config]`, as clients send it when there is no end slot
        let result = setup
            .rpc
            .get_blocks(
                Some(setup.context.clone()),
                65,
                Some(RpcBlocksConfigWrapper::ConfigOnly(Some(RpcContextConfig {
                    commitment: Some(CommitmentConfig::finalized()),
                    min_context_slot: None,
                }))),
                None,
            )
            .await
            .unwrap();
        assert_eq!(result, (65..=99).collect::<Vec<_>>());

        let result = setup
            .rpc
            .get_blocks(
                Some(setup.context.clone()),
                65,
                Some(RpcBlocksConfigWrapper::ConfigOnly(Some(RpcContextConfig {
                    commitment: Some(CommitmentConfig::processed()),
                    min_context_slot: Some(101),
                }))),
                None,
            )
            .await;
        assert!(result.is_err());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_get_blocks_min_context_slot() {
        let setup = TestSetup::new_with_features(
            SurfpoolFullRpc,
            surfpool_types::SvmFeatureConfig::new().enable(agave_feature_set::alpenglow::id()),
        );

        insert_test_blocks(&setup, 100..=110);

        // Slot 110 is processed, but is newer than the finalized slot (109).
        let result = setup
            .rpc
            .get_blocks(
                Some(setup.context.clone()),
                100,
                Some(RpcBlocksConfigWrapper::EndSlotOnly(Some(105))),
                Some(RpcContextConfig {
                    commitment: Some(CommitmentConfig::finalized()),
                    min_context_slot: Some(110),
                }),
            )
            .await;

        assert!(result.is_err());

        let result = setup
            .rpc
            .get_blocks(
                Some(setup.context.clone()),
                105,
                Some(RpcBlocksConfigWrapper::EndSlotOnly(Some(108))),
                Some(RpcContextConfig {
                    commitment: Some(CommitmentConfig {
                        commitment: CommitmentLevel::Processed,
                    }),
                    min_context_slot: Some(105),
                }),
            )
            .await
            .unwrap();

        assert_eq!(result, vec![105, 106, 107, 108]);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_get_blocks_sparse_blocks() {
        let setup = TestSetup::new(SurfpoolFullRpc);

        // sparse blocks (only some slots have blocks stored, but all can be reconstructed)
        insert_test_blocks(&setup, vec![100, 102, 105, 107, 110]);

        let result = setup
            .rpc
            .get_blocks(
                Some(setup.context.clone()),
                100,
                Some(RpcBlocksConfigWrapper::EndSlotOnly(Some(115))),
                None,
            )
            .await
            .unwrap();

        // With sparse block storage, all slots in range up to latest_slot are returned
        // insert_test_blocks sets latest_slot to 110 (max of inserted slots)
        let expected: Vec<Slot> = (100..=110).collect();
        assert_eq!(result, expected);
    }

    #[test_case(false; "tower_bft")]
    #[test_case(true; "alpenglow")]
    #[tokio::test(flavor = "multi_thread")]
    async fn test_get_blocks_leaves_out_slots_a_time_travel_skipped(alpenglow: bool) {
        let features = if alpenglow {
            surfpool_types::SvmFeatureConfig::new().enable(agave_feature_set::alpenglow::id())
        } else {
            surfpool_types::SvmFeatureConfig::new().disable(agave_feature_set::alpenglow::id())
        };
        let setup = TestSetup::new_with_features(SurfpoolFullRpc, features);
        let last_block = setup.context.svm_locker.with_svm_writer(|svm_writer| {
            svm_writer.confirm_current_block().unwrap();
            let last_block = svm_writer.get_latest_absolute_slot() - 1;
            svm_writer.travel_to(last_block + 10).unwrap();
            svm_writer.confirm_current_block().unwrap();
            last_block
        });
        let landing = last_block + 10;

        let blocks = setup
            .rpc
            .get_blocks(Some(setup.context.clone()), last_block, None, None)
            .await
            .unwrap();
        assert_eq!(blocks, vec![last_block, landing, landing + 1]);

        let skipped = last_block + 1;
        let block_time = setup
            .rpc
            .get_block_time(Some(setup.context.clone()), skipped)
            .await
            .unwrap_err();
        // Alpenglow has rooted the gap; TowerBFT still reports BlockNotAvailable.
        let expected_error = if alpenglow { -32007 } else { -32004 };
        assert_eq!(block_time.code.code(), expected_error);
        let block = setup
            .rpc
            .get_block(
                Some(setup.context.clone()),
                skipped,
                Some(RpcEncodingConfigWrapper::Current(Some(RpcBlockConfig {
                    commitment: Some(CommitmentConfig::confirmed()),
                    ..RpcBlockConfig::default()
                }))),
            )
            .await
            .unwrap_err();
        assert_eq!(block.code.code(), expected_error);
    }

    // helper to insert blocks into the SVM at specific slots
    fn confirm_blocks(setup: &TestSetup<SurfpoolFullRpc>, count: u64) {
        setup.context.svm_locker.with_svm_writer(|svm_writer| {
            for _ in 0..count {
                svm_writer.confirm_current_block().unwrap();
            }
        });
    }

    fn insert_test_blocks<I>(setup: &TestSetup<SurfpoolFullRpc>, slots: I)
    where
        I: IntoIterator<Item = u64>,
    {
        let slots: Vec<u64> = slots.into_iter().collect();
        setup.context.svm_locker.with_svm_writer(|svm_writer| {
            for slot in slots.iter() {
                // A block at every slot from 0: the block at slot `s` is the `s + 1`th, and
                // its hash is the synthetic one of the height before it.
                svm_writer
                    .blocks
                    .store(
                        *slot,
                        BlockHeader {
                            hash: SyntheticBlockhash::new(*slot).to_string(),
                            previous_blockhash: SyntheticBlockhash::new(slot.saturating_sub(1))
                                .to_string(),
                            block_time: chrono::Utc::now().timestamp_millis(),
                            block_height: slot + 1,
                            parent_slot: slot.saturating_sub(1),
                            signatures: vec![],
                        },
                    )
                    .unwrap();
            }
            svm_writer.latest_epoch_info.absolute_slot = slots.into_iter().max().unwrap_or(0);
        });
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_get_blocks_local_only() {
        let setup = TestSetup::new(SurfpoolFullRpc);

        insert_test_blocks(&setup, 50..=100);

        // request blocks 75-90 (all local)
        let result = setup
            .rpc
            .get_blocks(
                Some(setup.context),
                75,
                Some(RpcBlocksConfigWrapper::EndSlotOnly(Some(90))),
                None,
            )
            .await
            .unwrap();

        let expected: Vec<Slot> = (75..=90).collect();
        assert_eq!(result, expected, "Should return all local blocks in range");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_get_blocks_no_remote_context() {
        let setup = TestSetup::new(SurfpoolFullRpc);

        insert_test_blocks(&setup, 50..=100);

        let result = setup
            .rpc
            .get_blocks(
                Some(setup.context),
                INITIAL_SLOT,
                Some(RpcBlocksConfigWrapper::EndSlotOnly(Some(60))),
                None,
            )
            .await
            .unwrap();

        // With sparse block storage, all slots in range are returned (empty blocks reconstructed)
        // local_min is now 0, so slots 10-60 are all within local range
        let expected: Vec<Slot> = (INITIAL_SLOT..=60).collect();
        assert_eq!(
            result, expected,
            "Should return all local blocks in range including reconstructed empty blocks"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_get_blocks_remote_fetch_below_local_minimum() {
        let setup = TestSetup::new(SurfpoolFullRpc);

        let local_slots = vec![50, 51, 52, 60, 61, 70, 80, 90, 100];
        insert_test_blocks(&setup, local_slots.clone());

        // Verify stored blocks minimum (used to be the local_min, but with sparse storage local_min is always 0)
        let stored_min = setup
            .context
            .svm_locker
            .with_svm_reader(|svm_reader| svm_reader.blocks.keys().unwrap().into_iter().min());
        assert_eq!(
            stored_min,
            Some(50),
            "Stored blocks minimum should be slot 50"
        );

        let start_slot = INITIAL_SLOT;
        // case 1: request blocks 31-40 (entirely "before" stored blocks, but within reconstructible range)
        // With sparse storage, local_min is 0, so slots 31-40 are all within local range
        let result = setup
            .rpc
            .get_blocks(
                Some(setup.context.clone()),
                start_slot,
                Some(RpcBlocksConfigWrapper::EndSlotOnly(Some(40))),
                None,
            )
            .await
            .unwrap();

        // With sparse storage, all slots in range up to latest_slot (100) can be reconstructed
        let expected: Vec<Slot> = (start_slot..=40).collect();
        assert_eq!(
            result, expected,
            "Should return all slots in range (empty blocks are reconstructed)"
        );

        // case 2: request blocks 31-60 (spans entire reconstructible range)
        let result = setup
            .rpc
            .get_blocks(
                Some(setup.context.clone()),
                start_slot,
                Some(RpcBlocksConfigWrapper::EndSlotOnly(Some(60))),
                None,
            )
            .await
            .unwrap();

        let expected: Vec<Slot> = (start_slot..=60).collect();
        assert_eq!(
            result, expected,
            "Should return all local slots (empty blocks reconstructed)"
        );

        // case 3: request blocks 45-55
        let result = setup
            .rpc
            .get_blocks(
                Some(setup.context.clone()),
                45,
                Some(RpcBlocksConfigWrapper::EndSlotOnly(Some(55))),
                None,
            )
            .await
            .unwrap();

        let expected: Vec<Slot> = (45..=55).collect();
        assert_eq!(
            result, expected,
            "Should return all slots in range (empty blocks reconstructed)"
        );

        // case 4: Request blocks 55-65
        let result = setup
            .rpc
            .get_blocks(
                Some(setup.context),
                55,
                Some(RpcBlocksConfigWrapper::EndSlotOnly(Some(65))),
                None,
            )
            .await
            .unwrap();

        let expected: Vec<Slot> = (55..=65).collect();
        assert_eq!(
            result, expected,
            "Should return all slots in range (empty blocks reconstructed)"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_get_blocks_all_below_range_mock_remote() {
        let setup = TestSetup::new(SurfpoolFullRpc);

        insert_test_blocks(&setup, 100..=150);

        setup.context.svm_locker.with_svm_writer(|svm_writer| {
            svm_writer.latest_epoch_info.absolute_slot = 200; // set to 200 so all blocks are "committed"
        });

        let (stored_min, latest_slot) = setup.context.svm_locker.with_svm_reader(|svm_reader| {
            let min = svm_reader.blocks.keys().unwrap().into_iter().min();
            let latest = svm_reader.get_latest_absolute_slot();
            (min, latest)
        });
        assert_eq!(stored_min, Some(100), "Stored blocks minimum should be 100");
        assert_eq!(latest_slot, 200, "Latest slot should be 200");
        let start_slot = INITIAL_SLOT;
        // Case 1: slots start_slot-50 - with sparse storage, all slots in range are returned
        let result = setup
            .rpc
            .get_blocks(
                Some(setup.context.clone()),
                start_slot,
                Some(RpcBlocksConfigWrapper::EndSlotOnly(Some(50))),
                None,
            )
            .await
            .unwrap();

        let expected: Vec<Slot> = (start_slot..=50).collect();
        assert_eq!(
            result, expected,
            "Should return all slots (empty blocks reconstructed)"
        );

        // case 3: Request blocks 80-120
        let result = setup
            .rpc
            .get_blocks(
                Some(setup.context),
                80,
                Some(RpcBlocksConfigWrapper::EndSlotOnly(Some(120))),
                None,
            )
            .await
            .unwrap();

        let expected: Vec<Slot> = (80..=120).collect();
        assert_eq!(result, expected, "Should return all slots 80-120");
    }

    #[test]
    fn test_get_max_shred_insert_slot() {
        let setup = TestSetup::new(SurfpoolFullRpc);

        let result = setup
            .rpc
            .get_max_shred_insert_slot(Some(setup.context.clone()))
            .unwrap();
        let stake_min_delegation = setup
            .rpc
            .get_stake_minimum_delegation(Some(setup.context.clone()), None)
            .unwrap();

        let expected_slot = setup
            .context
            .svm_locker
            .with_svm_reader(|svm_reader| svm_reader.get_latest_absolute_slot());

        assert_eq!(result, expected_slot);
        assert_eq!(stake_min_delegation.context.slot, expected_slot);
        // The mainnet feature set activates the v5 stake program, so one SOL.
        assert_eq!(stake_min_delegation.value, 1_000_000_000);
    }

    #[test]
    fn test_get_max_retransmit_slot() {
        let setup = TestSetup::new(SurfpoolFullRpc);

        let result = setup
            .rpc
            .get_max_retransmit_slot(Some(setup.context.clone()))
            .unwrap();
        let slot = setup
            .context
            .clone()
            .svm_locker
            .with_svm_reader(|svm_reader| svm_reader.get_latest_absolute_slot());

        assert_eq!(result, slot)
    }

    #[test]
    fn test_get_cluster_nodes() {
        let mut setup = TestSetup::new(SurfpoolFullRpc);
        setup.context.rpc_config.tpu_quic_port = 8004;

        let cluster_nodes = setup.rpc.get_cluster_nodes(Some(setup.context)).unwrap();

        assert_eq!(
            cluster_nodes,
            vec![RpcContactInfo {
                pubkey: SURFPOOL_IDENTITY_PUBKEY.to_string(),
                client_id: None,
                gossip: Some("127.0.0.1:8001".parse().unwrap()),
                tvu: None,
                tpu: Some("127.0.0.1:8003".parse().unwrap()),
                tpu_quic: Some("127.0.0.1:8004".parse().unwrap()),
                tpu_forwards: None,
                tpu_forwards_quic: None,
                tpu_vote: None,
                serve_repair: None,
                rpc: Some("127.0.0.1:8899".parse().unwrap()),
                pubsub: Some("127.0.0.1:8900".parse().unwrap()),
                version: None,
                feature_set: None,
                shred_version: None,
            }]
        );
    }

    #[test]
    fn test_get_stake_minimum_delegation_default() {
        let setup = TestSetup::new(SurfpoolFullRpc);

        let result = setup
            .rpc
            .get_max_shred_insert_slot(Some(setup.context.clone()))
            .unwrap();

        let stake_min_delegation = setup
            .rpc
            .get_stake_minimum_delegation(Some(setup.context.clone()), None)
            .unwrap();

        let expected_slot = setup
            .context
            .svm_locker
            .with_svm_reader(|svm_reader| svm_reader.get_latest_absolute_slot());

        assert_eq!(result, expected_slot);
        assert_eq!(stake_min_delegation.context.slot, expected_slot);
        // The mainnet feature set activates the v5 stake program, so one SOL.
        assert_eq!(stake_min_delegation.value, 1_000_000_000);
    }

    #[test]
    fn test_get_stake_minimum_delegation_with_finalized_commitment() {
        let setup = TestSetup::new(SurfpoolFullRpc);

        let config = Some(RpcContextConfig {
            commitment: Some(CommitmentConfig {
                commitment: CommitmentLevel::Finalized,
            }),
            min_context_slot: None,
        });

        let result = setup
            .rpc
            .get_stake_minimum_delegation(Some(setup.context.clone()), config)
            .unwrap();

        // Should return finalized slot
        let expected_slot = setup.context.svm_locker.with_svm_reader(|svm_reader| {
            svm_reader
                .get_latest_absolute_slot()
                .saturating_sub(svm_reader.finalization_slot_threshold())
        });

        assert_eq!(result.context.slot, expected_slot);
        assert_eq!(result.value, 1_000_000_000);
    }

    #[test]
    fn test_get_stake_minimum_delegation_without_v5_stake_program() {
        let setup = TestSetup::new_with_features(
            SurfpoolFullRpc,
            surfpool_types::SvmFeatureConfig::new()
                .disable(agave_feature_set::upgrade_bpf_stake_program_to_v5::id()),
        );

        let result = setup
            .rpc
            .get_stake_minimum_delegation(Some(setup.context.clone()), None)
            .unwrap();

        assert_eq!(result.value, 1);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_is_blockhash_valid_recent_blockhash() {
        let setup = TestSetup::new(SurfpoolFullRpc);

        // Get the current recent blockhash from the SVM
        let recent_blockhash = setup
            .context
            .svm_locker
            .with_svm_reader(|svm| svm.latest_blockhash());

        let result = setup
            .rpc
            .is_blockhash_valid(
                Some(setup.context.clone()),
                recent_blockhash.to_string(),
                None,
            )
            .unwrap();

        assert_eq!(result.value, true);
        assert!(result.context.slot > 0);

        // Test with explicit processed commitment
        let result_processed = setup
            .rpc
            .is_blockhash_valid(
                Some(setup.context.clone()),
                recent_blockhash.to_string(),
                Some(RpcContextConfig {
                    commitment: Some(CommitmentConfig {
                        commitment: CommitmentLevel::Processed,
                    }),
                    min_context_slot: None,
                }),
            )
            .unwrap();

        assert_eq!(result_processed.value, true);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_is_blockhash_valid_invalid_blockhash() {
        let setup = TestSetup::new(SurfpoolFullRpc);

        let fake_blockhash = Hash::new_from_array([1u8; 32]);

        // Non-existent blockhash returns false
        let result = setup
            .rpc
            .is_blockhash_valid(
                Some(setup.context.clone()),
                fake_blockhash.to_string(),
                None,
            )
            .unwrap();

        assert_eq!(result.value, false);

        // Test with different commitment levels - should still be false
        let result_confirmed = setup
            .rpc
            .is_blockhash_valid(
                Some(setup.context.clone()),
                fake_blockhash.to_string(),
                Some(RpcContextConfig {
                    commitment: Some(CommitmentConfig {
                        commitment: CommitmentLevel::Confirmed,
                    }),
                    min_context_slot: None,
                }),
            )
            .unwrap();

        assert_eq!(result_confirmed.value, false);

        // Test another fake blockhash to be thorough
        let another_fake = Hash::new_from_array([255u8; 32]);
        let result2 = setup
            .rpc
            .is_blockhash_valid(Some(setup.context.clone()), another_fake.to_string(), None)
            .unwrap();

        assert_eq!(result2.value, false);

        let invalid_result = setup.rpc.is_blockhash_valid(
            Some(setup.context.clone()),
            "invalid-blockhash-format".to_string(),
            None,
        );

        assert!(invalid_result.is_err());

        let short_result =
            setup
                .rpc
                .is_blockhash_valid(Some(setup.context.clone()), "123".to_string(), None);
        assert!(short_result.is_err());

        // Test with invalid base58 characters
        let invalid_chars_result =
            setup
                .rpc
                .is_blockhash_valid(Some(setup.context.clone()), "0OIl".to_string(), None);
        assert!(invalid_chars_result.is_err());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_is_blockhash_valid_commitment_and_context_slot() {
        let setup = TestSetup::new_with_features(
            SurfpoolFullRpc,
            surfpool_types::SvmFeatureConfig::new().enable(agave_feature_set::alpenglow::id()),
        );

        // Set up some block history to test commitment levels
        insert_test_blocks(&setup, 70..=100);

        let recent_blockhash = setup
            .context
            .svm_locker
            .with_svm_reader(|svm| svm.latest_blockhash());

        // Test processed commitment (should use latest slot = 100)
        let processed_result = setup
            .rpc
            .is_blockhash_valid(
                Some(setup.context.clone()),
                recent_blockhash.to_string(),
                Some(RpcContextConfig {
                    commitment: Some(CommitmentConfig {
                        commitment: CommitmentLevel::Processed,
                    }),
                    min_context_slot: None,
                }),
            )
            .unwrap();

        assert_eq!(processed_result.value, true);
        assert_eq!(processed_result.context.slot, 100);

        // Test confirmed commitment (should use slot = 99)
        let confirmed_result = setup
            .rpc
            .is_blockhash_valid(
                Some(setup.context.clone()),
                recent_blockhash.to_string(),
                Some(RpcContextConfig {
                    commitment: Some(CommitmentConfig {
                        commitment: CommitmentLevel::Confirmed,
                    }),
                    min_context_slot: None,
                }),
            )
            .unwrap();

        assert_eq!(confirmed_result.value, true);
        assert_eq!(confirmed_result.context.slot, 99);

        // Alpenglow finalized commitment uses the confirmed slot (99).
        let finalized_result = setup
            .rpc
            .is_blockhash_valid(
                Some(setup.context.clone()),
                recent_blockhash.to_string(),
                Some(RpcContextConfig {
                    commitment: Some(CommitmentConfig {
                        commitment: CommitmentLevel::Finalized,
                    }),
                    min_context_slot: None,
                }),
            )
            .unwrap();

        assert_eq!(finalized_result.value, true);
        assert_eq!(finalized_result.context.slot, 99);

        // Test min_context_slot validation - should succeed when slot is high enough
        let min_context_success = setup
            .rpc
            .is_blockhash_valid(
                Some(setup.context.clone()),
                recent_blockhash.to_string(),
                Some(RpcContextConfig {
                    commitment: Some(CommitmentConfig {
                        commitment: CommitmentLevel::Processed,
                    }),
                    min_context_slot: Some(95),
                }),
            )
            .unwrap();

        assert_eq!(min_context_success.value, true);

        // Test min_context_slot validation - should fail when slot is too low
        let min_context_failure = setup.rpc.is_blockhash_valid(
            Some(setup.context.clone()),
            recent_blockhash.to_string(),
            Some(RpcContextConfig {
                commitment: Some(CommitmentConfig {
                    commitment: CommitmentLevel::Finalized,
                }),
                min_context_slot: Some(100),
            }),
        );

        assert!(min_context_failure.is_err());
    }

    #[ignore = "requires-network"]
    #[tokio::test(flavor = "multi_thread")]
    async fn test_minimum_ledger_slot_from_remote() {
        // Forwarding to remote mainnet
        let remote_client = SurfnetRemoteClient::new("https://api.mainnet-beta.solana.com");
        let mut setup = TestSetup::new(SurfpoolFullRpc);
        setup.context.remote_rpc_client = Some(remote_client);

        let result = setup
            .rpc
            .minimum_ledger_slot(Some(setup.context))
            .await
            .unwrap();

        assert!(
            result > 0,
            "Mainnet should return a valid minimum ledger slot > 0"
        );
        println!("Mainnet minimum ledger slot: {}", result);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_minimum_ledger_slot_missing_context_fails() {
        // fail gracefully when called without metadata context
        let setup = TestSetup::new(SurfpoolFullRpc);

        let result = setup.rpc.minimum_ledger_slot(None).await;

        assert!(
            result.is_err(),
            "Should fail when called without metadata context"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_minimum_ledger_slot_finds_minimum() {
        // With sparse block storage, minimum ledger slot is always INITIAL_SLOT for local surfnets
        let setup = TestSetup::new(SurfpoolFullRpc);

        insert_test_blocks(&setup, vec![500, 100, 1000, 50, 750]);

        let result = setup
            .rpc
            .minimum_ledger_slot(Some(setup.context))
            .await
            .unwrap();

        // With sparse block storage, get_first_local_slot() returns 0 since all
        // blocks from slot 0 can be reconstructed on-the-fly
        assert_eq!(
            result, INITIAL_SLOT,
            "Should return INITIAL_SLOT since empty blocks can be reconstructed from that slot"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_get_inflation_reward() {
        let setup = TestSetup::new(SurfpoolFullRpc);

        let (epoch, effective_slot) =
            setup
                .context
                .clone()
                .svm_locker
                .with_svm_reader(|svm_reader| {
                    (
                        svm_reader.latest_epoch_info().epoch,
                        svm_reader.get_latest_absolute_slot(),
                    )
                });

        let result = setup
            .rpc
            .get_inflation_reward(
                Some(setup.context),
                vec![Pubkey::new_unique().to_string()],
                None,
            )
            .await
            .unwrap();

        assert_eq!(
            result[0],
            Some(RpcInflationReward {
                epoch,
                effective_slot,
                amount: 0,
                post_balance: 0,
                commission: None,
                commission_bps: None,
            })
        )
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_full_rpc_rejects_too_many_inputs() {
        let setup = TestSetup::new(SurfpoolFullRpc);
        let invalid = |n| vec!["invalid".to_string(); n];
        let pubkeys = |n| {
            (0..n)
                .map(|_| Pubkey::new_unique().to_string())
                .collect::<Vec<_>>()
        };
        let assert_too_many = |err: Error, max: usize| {
            assert_eq!(err.code, jsonrpc_core::ErrorCode::InvalidParams);
            assert_eq!(err.message, format!("Too many inputs provided; max {max}"));
        };

        let err = setup
            .rpc
            .get_signature_statuses(Some(setup.context.clone()), invalid(257), None)
            .await
            .unwrap_err();
        assert_too_many(err, 256);
        let signatures = (0..256)
            .map(|_| Signature::new_unique().to_string())
            .collect();
        let statuses = setup
            .rpc
            .get_signature_statuses(Some(setup.context.clone()), signatures, None)
            .await
            .unwrap();
        assert_eq!(statuses.value.len(), 256);

        let err = setup
            .rpc
            .get_inflation_reward(Some(setup.context.clone()), invalid(33), None)
            .await
            .unwrap_err();
        assert_too_many(err, 32);
        let rewards = setup
            .rpc
            .get_inflation_reward(Some(setup.context.clone()), pubkeys(32), None)
            .await
            .unwrap();
        assert_eq!(rewards.len(), 32);

        let err = setup
            .rpc
            .get_recent_prioritization_fees(Some(setup.context.clone()), Some(invalid(129)))
            .await
            .unwrap_err();
        assert_too_many(err, 128);
        setup
            .rpc
            .get_recent_prioritization_fees(Some(setup.context.clone()), Some(pubkeys(128)))
            .await
            .unwrap();
        setup
            .rpc
            .get_recent_prioritization_fees(Some(setup.context), None)
            .await
            .unwrap();
    }

    /// tests for skip_sig_verify feature
    mod test_skip_sig_verify {
        use solana_client::rpc_config::RpcSendTransactionConfig;
        use solana_signature::Signature;

        use super::*;

        fn build_transaction_with_invalid_signature(
            payer: &Keypair,
            recipient: &Pubkey,
            recent_blockhash: &Hash,
        ) -> VersionedTransaction {
            let msg = VersionedMessage::Legacy(LegacyMessage::new_with_blockhash(
                &[system_instruction::transfer(
                    &payer.pubkey(),
                    recipient,
                    LAMPORTS_PER_SOL,
                )],
                Some(&payer.pubkey()),
                recent_blockhash,
            ));

            VersionedTransaction {
                signatures: vec![Signature::new_unique()],
                message: msg,
            }
        }

        #[tokio::test(flavor = "multi_thread")]
        async fn test_send_transaction_with_skip_sig_verify_succeeds() {
            let payer = Keypair::new();
            let recipient = Pubkey::new_unique();
            let (mempool_tx, mempool_rx) = crossbeam_channel::unbounded();
            let setup = TestSetup::new_with_mempool(SurfpoolFullRpc, mempool_tx);
            let recent_blockhash = setup
                .context
                .svm_locker
                .with_svm_reader(|svm_reader| svm_reader.latest_blockhash());

            let _ = setup
                .context
                .svm_locker
                .0
                .write()
                .await
                .airdrop(&payer.pubkey(), 2 * LAMPORTS_PER_SOL);

            let tx =
                build_transaction_with_invalid_signature(&payer, &recipient, &recent_blockhash);
            let tx_encoded = bs58::encode(bincode::serialize(&tx).unwrap()).into_string();

            let config = SurfpoolRpcSendTransactionConfig {
                base: RpcSendTransactionConfig::default(),
                skip_sig_verify: Some(true),
            };

            let setup_clone = setup.clone();
            let handle = hiro_system_kit::thread_named("send_tx_skip_verify")
                .spawn(move || {
                    hiro_system_kit::nestable_block_on(setup_clone.rpc.send_transaction(
                        Some(setup_clone.context),
                        tx_encoded,
                        Some(config),
                    ))
                })
                .unwrap();

            loop {
                match mempool_rx.recv() {
                    Ok(SimnetCommand::ProcessTransaction(_, tx, status_tx, _, _)) => {
                        let tx = into_versioned_transaction(tx);
                        let mut writer = setup.context.svm_locker.0.write().await;
                        let slot = writer.get_latest_absolute_slot();
                        writer.transactions_queued_for_confirmation.push_back((
                            tx.clone(),
                            status_tx.clone(),
                            None,
                        ));
                        let sig = tx.signatures[0];
                        let tx_with_status_meta = TransactionWithStatusMeta {
                            slot,
                            transaction: tx,
                            ..Default::default()
                        };
                        let mutated_accounts = std::collections::HashSet::new();
                        writer
                            .transactions
                            .store(
                                sig.to_string(),
                                SurfnetTransactionStatus::processed(
                                    tx_with_status_meta,
                                    mutated_accounts,
                                ),
                            )
                            .unwrap();
                        status_tx
                            .send(TransactionStatusEvent::Success(
                                TransactionConfirmationStatus::Processed,
                            ))
                            .unwrap();
                        break;
                    }
                    _ => continue,
                }
            }

            let result = handle.join().unwrap();
            assert!(
                result.is_ok(),
                "Transaction with skip_sig_verify=true should succeed: {:?}",
                result
            );
        }

        #[test]
        fn test_surfpool_rpc_send_transaction_config_json_serialization() {
            // Test that the config serializes correctly with serde flatten
            let config = SurfpoolRpcSendTransactionConfig {
                base: RpcSendTransactionConfig {
                    skip_preflight: true,
                    ..Default::default()
                },
                skip_sig_verify: Some(true),
            };

            let json = serde_json::to_string(&config).unwrap();
            assert!(json.contains("skipSigVerify"));
            assert!(json.contains("skipPreflight"));

            // Verify it can be deserialized back
            let parsed: SurfpoolRpcSendTransactionConfig = serde_json::from_str(&json).unwrap();
            assert_eq!(parsed.skip_sig_verify, Some(true));
            assert!(parsed.base.skip_preflight);
        }

        #[test]
        fn test_surfpool_rpc_send_transaction_config_backwards_compatible() {
            // Test that a standard Solana RPC config can be parsed (skip_sig_verify absent)
            let json = r#"{"skipPreflight": true}"#;
            let parsed: SurfpoolRpcSendTransactionConfig = serde_json::from_str(json).unwrap();
            assert!(parsed.base.skip_preflight);
            assert!(
                parsed.skip_sig_verify.is_none(),
                "skip_sig_verify should be None when not provided"
            );
        }

        #[test]
        fn test_surfpool_rpc_send_transaction_config_defaults() {
            let config = SurfpoolRpcSendTransactionConfig::default();
            assert!(
                config.skip_sig_verify.is_none(),
                "skip_sig_verify should default to None"
            );
            assert!(
                !config.base.skip_preflight,
                "skip_preflight should default to false"
            );
        }

        #[test]
        fn test_surfpool_rpc_send_transaction_config_with_skip_sig_verify() {
            let config = SurfpoolRpcSendTransactionConfig {
                base: RpcSendTransactionConfig::default(),
                skip_sig_verify: Some(true),
            };
            assert_eq!(config.skip_sig_verify, Some(true));

            let config_false = SurfpoolRpcSendTransactionConfig {
                base: RpcSendTransactionConfig::default(),
                skip_sig_verify: Some(false),
            };
            assert_eq!(config_false.skip_sig_verify, Some(false));
        }
    }

    mod test_skip_blockhash_check {
        use super::*;

        fn build_transaction_with_invalid_blockhash(
            payer: &Keypair,
            recipient: &Pubkey,
            lamports: u64,
        ) -> VersionedTransaction {
            build_legacy_transaction(
                &payer.pubkey(),
                &[payer],
                &[system_instruction::transfer(
                    &payer.pubkey(),
                    recipient,
                    lamports,
                )],
                &Hash::new_unique(),
            )
        }

        #[tokio::test(flavor = "multi_thread")]
        async fn test_simulate_transaction_invalid_blockhash_fails_by_default() {
            let payer = Keypair::new();
            let recipient = Pubkey::new_unique();
            let lamports = LAMPORTS_PER_SOL;
            let setup = TestSetup::new_with_serial_vm_executor(SurfpoolFullRpc);

            let _ = setup
                .rpc
                .request_airdrop(
                    Some(setup.context.clone()),
                    payer.pubkey().to_string(),
                    2 * lamports,
                    None,
                )
                .unwrap();

            let tx = build_transaction_with_invalid_blockhash(&payer, &recipient, lamports);
            assert!(
                !setup.context.svm_locker.with_svm_reader(|svm_reader| {
                    svm_reader.check_blockhash_is_recent(tx.message.recent_blockhash())
                }),
                "test transaction should use a non-recent blockhash"
            );

            let simulation_res = setup
                .rpc
                .simulate_transaction(
                    Some(setup.context),
                    bs58::encode(bincode::serialize(&tx).unwrap()).into_string(),
                    Some(RpcSimulateTransactionConfig {
                        sig_verify: true,
                        replace_recent_blockhash: false,
                        commitment: Some(CommitmentConfig::finalized()),
                        encoding: None,
                        accounts: Some(RpcSimulateTransactionAccountsConfig {
                            encoding: None,
                            addresses: vec![recipient.to_string()],
                        }),
                        min_context_slot: None,
                        inner_instructions: false,
                    }),
                )
                .await
                .unwrap();

            assert_eq!(
                simulation_res.value.err,
                Some(TransactionError::BlockhashNotFound.into())
            );
        }

        #[tokio::test(flavor = "multi_thread")]
        async fn test_simulate_transaction_invalid_blockhash_succeeds_when_skipped() {
            let payer = Keypair::new();
            let recipient = Pubkey::new_unique();
            let lamports = LAMPORTS_PER_SOL;
            let setup = TestSetup::new_with_serial_vm_executor(SurfpoolFullRpc);

            setup
                .context
                .svm_locker
                .with_svm_writer(|svm_writer| svm_writer.skip_blockhash_check = true);

            let _ = setup
                .rpc
                .request_airdrop(
                    Some(setup.context.clone()),
                    payer.pubkey().to_string(),
                    2 * lamports,
                    None,
                )
                .unwrap();

            let tx = build_transaction_with_invalid_blockhash(&payer, &recipient, lamports);
            assert!(
                !setup.context.svm_locker.with_svm_reader(|svm_reader| {
                    svm_reader.check_blockhash_is_recent(tx.message.recent_blockhash())
                }),
                "test transaction should use a non-recent blockhash"
            );

            let simulation_res = setup
                .rpc
                .simulate_transaction(
                    Some(setup.context),
                    bs58::encode(bincode::serialize(&tx).unwrap()).into_string(),
                    Some(RpcSimulateTransactionConfig {
                        sig_verify: true,
                        replace_recent_blockhash: false,
                        commitment: Some(CommitmentConfig::finalized()),
                        encoding: None,
                        accounts: Some(RpcSimulateTransactionAccountsConfig {
                            encoding: None,
                            addresses: vec![recipient.to_string()],
                        }),
                        min_context_slot: None,
                        inner_instructions: false,
                    }),
                )
                .await
                .unwrap();

            assert_eq!(simulation_res.value.err, None);
        }
    }

    /// A validator reads the blockhash and the context slot from one bank, so the context slot
    /// and `lastValidBlockHeight` keep one offset while blocks are produced.
    #[tokio::test(flavor = "multi_thread")]
    async fn latest_blockhash_and_its_context_slot_come_from_one_read() {
        let setup = TestSetup::new(SurfpoolFullRpc);
        let locker = setup.context.svm_locker.clone();
        for _ in 0..3 {
            locker.confirm_current_block(&None).await.unwrap();
        }
        let ctx = || Some(setup.context.clone());
        let processed = Some(RpcContextConfig {
            commitment: Some(CommitmentConfig::processed()),
            min_context_slot: None,
        });
        let offset = |response: RpcResponse<RpcBlockhash>| {
            response.value.last_valid_block_height as i64 - response.context.slot as i64
        };
        let expected = offset(setup.rpc.get_latest_blockhash(ctx(), processed).unwrap());

        let producer = tokio::spawn(async move {
            for _ in 0..300 {
                locker.confirm_current_block(&None).await.unwrap();
            }
        });
        let mut offsets = std::collections::BTreeSet::new();
        loop {
            offsets.insert(offset(
                setup.rpc.get_latest_blockhash(ctx(), processed).unwrap(),
            ));
            if producer.is_finished() {
                break;
            }
        }
        producer.await.unwrap();
        assert_eq!(offsets, [expected].into());
    }

    /// A validator answers these from the bank its commitment selects (`get_bank_with_config`),
    /// so the value and the context slot are the finalized bank's, not the tip's.
    #[test_case(false; "tower_bft")]
    #[test_case(true; "alpenglow")]
    #[tokio::test(flavor = "multi_thread")]
    async fn reads_answer_from_the_slot_their_commitment_names(alpenglow: bool) {
        use crate::rpc::{
            bank_data::{BankData, SurfpoolBankDataRpc},
            minimal::{Minimal, SurfpoolMinimalRpc},
        };

        let features = if alpenglow {
            surfpool_types::SvmFeatureConfig::new().enable(agave_feature_set::alpenglow::id())
        } else {
            surfpool_types::SvmFeatureConfig::new().disable(agave_feature_set::alpenglow::id())
        };
        let setup = TestSetup::new_with_features(SurfpoolFullRpc, features);
        let locker = &setup.context.svm_locker;
        for _ in 0..40 {
            locker.confirm_current_block(&None).await.unwrap();
        }
        let ctx = || Some(setup.context.clone());
        let finalized = Some(RpcContextConfig {
            commitment: Some(CommitmentConfig::finalized()),
            min_context_slot: None,
        });
        let finalized_slot = SurfpoolMinimalRpc.get_slot(ctx(), finalized).unwrap();
        let tip_blockhash = locker.with_svm_reader(|svm| svm.latest_blockhash());

        let epoch_info = SurfpoolMinimalRpc.get_epoch_info(ctx(), finalized).unwrap();
        assert_eq!(
            (epoch_info.absolute_slot, epoch_info.block_height),
            (
                finalized_slot,
                SurfpoolMinimalRpc
                    .get_block_height(ctx(), finalized)
                    .unwrap()
            )
        );

        let valid = setup
            .rpc
            .is_blockhash_valid(ctx(), tip_blockhash.to_string(), finalized)
            .unwrap();
        assert_eq!(valid.context.slot, finalized_slot);
        assert_eq!(valid.value, alpenglow);
        assert_eq!(
            locker.get_latest_absolute_slot() - finalized_slot,
            if alpenglow { 1 } else { 31 }
        );

        let payer = Keypair::new();
        let tx = Transaction::new_signed_with_payer(
            &[transfer(&payer.pubkey(), &Pubkey::new_unique(), 1)],
            Some(&payer.pubkey()),
            &[&payer],
            tip_blockhash,
        );
        let simulated = setup
            .rpc
            .simulate_transaction(
                ctx(),
                BASE64_STANDARD.encode(bincode::serialize(&tx).unwrap()),
                Some(RpcSimulateTransactionConfig {
                    replace_recent_blockhash: true,
                    encoding: Some(UiTransactionEncoding::Base64),
                    ..Default::default()
                }),
            )
            .await
            .unwrap();
        let latest = setup.rpc.get_latest_blockhash(ctx(), finalized).unwrap();
        assert_eq!(
            (
                simulated.context.slot,
                simulated.value.replacement_blockhash
            ),
            (finalized_slot, Some(latest.value))
        );

        let production = SurfpoolBankDataRpc
            .get_block_production(
                ctx(),
                Some(solana_client::rpc_config::RpcBlockProductionConfig {
                    commitment: Some(CommitmentConfig::finalized()),
                    ..Default::default()
                }),
            )
            .unwrap();
        assert_eq!(
            (production.context.slot, production.value.range.last_slot),
            (finalized_slot, finalized_slot)
        );
    }

    /// Every method taking `minContextSlot` judges it against the slot its commitment names, and
    /// reports that slot when it is not reached, as a validator's `get_bank_with_config` does.
    #[tokio::test(flavor = "multi_thread")]
    async fn min_context_slot_is_judged_against_the_slot_the_commitment_names() {
        use crate::rpc::{
            jito::{Jito, SurfpoolJitoRpc},
            minimal::{Minimal, SurfpoolMinimalRpc},
        };

        let setup = TestSetup::new(SurfpoolFullRpc);
        let ctx = || Some(setup.context.clone());
        let processed = setup.context.svm_locker.get_latest_absolute_slot();
        let confirmed = processed - 1;
        let commitment = Some(CommitmentConfig::confirmed());
        let min_context_slot = Some(confirmed + 1);
        let context_config = Some(RpcContextConfig {
            commitment,
            min_context_slot,
        });

        let payer = Keypair::new();
        let tx = Transaction::new_signed_with_payer(
            &[transfer(&payer.pubkey(), &Pubkey::new_unique(), 1)],
            Some(&payer.pubkey()),
            &[&payer],
            setup
                .context
                .svm_locker
                .with_svm_reader(|svm| svm.latest_blockhash()),
        );
        let message = BASE64_STANDARD.encode(wincode::serialize(&tx.message).unwrap());
        let tx = BASE64_STANDARD.encode(bincode::serialize(&tx).unwrap());
        let send_config = RpcSendTransactionConfig {
            encoding: Some(UiTransactionEncoding::Base64),
            preflight_commitment: Some(CommitmentLevel::Confirmed),
            min_context_slot,
            ..Default::default()
        };

        let results = vec![
            SurfpoolMinimalRpc
                .get_epoch_info(ctx(), context_config)
                .map(drop),
            SurfpoolMinimalRpc
                .get_block_height(ctx(), context_config)
                .map(drop),
            SurfpoolMinimalRpc
                .get_transaction_count(ctx(), context_config)
                .map(drop),
            setup
                .rpc
                .get_inflation_reward(
                    ctx(),
                    vec![],
                    Some(RpcEpochConfig {
                        epoch: None,
                        commitment,
                        min_context_slot,
                    }),
                )
                .await
                .map(drop),
            setup
                .rpc
                .send_transaction(
                    ctx(),
                    tx.clone(),
                    Some(SurfpoolRpcSendTransactionConfig {
                        base: send_config,
                        skip_sig_verify: None,
                    }),
                )
                .await
                .map(drop),
            setup
                .rpc
                .simulate_transaction(
                    ctx(),
                    tx.clone(),
                    Some(RpcSimulateTransactionConfig {
                        commitment,
                        min_context_slot,
                        encoding: Some(UiTransactionEncoding::Base64),
                        ..Default::default()
                    }),
                )
                .await
                .map(drop),
            setup
                .rpc
                .get_blocks(ctx(), 0, None, context_config)
                .await
                .map(drop),
            setup
                .rpc
                .get_blocks_with_limit(ctx(), 0, 1, context_config)
                .await
                .map(drop),
            setup
                .rpc
                .get_signatures_for_address(
                    ctx(),
                    Pubkey::new_unique().to_string(),
                    Some(RpcSignaturesForAddressConfig {
                        commitment,
                        min_context_slot,
                        ..Default::default()
                    }),
                )
                .await
                .map(drop),
            setup
                .rpc
                .get_latest_blockhash(ctx(), context_config)
                .map(drop),
            setup
                .rpc
                .is_blockhash_valid(ctx(), Hash::default().to_string(), context_config)
                .map(drop),
            setup
                .rpc
                .get_fee_for_message(ctx(), message, context_config)
                .await
                .map(drop),
            setup
                .rpc
                .get_stake_minimum_delegation(ctx(), context_config)
                .map(drop),
        ];
        let refused =
            |context_slot| Err(RpcCustomError::MinContextSlotNotReached { context_slot }.into());
        assert_eq!(results, vec![refused(confirmed); 13]);

        // Bundles skip preflight, so they are judged against the processed slot.
        let bundle = SurfpoolJitoRpc
            .send_bundle(
                ctx(),
                vec![tx],
                Some(RpcSendTransactionConfig {
                    min_context_slot: Some(processed + 1),
                    ..send_config
                }),
            )
            .await
            .map(drop);
        assert_eq!(bundle, refused(processed));
    }
}
