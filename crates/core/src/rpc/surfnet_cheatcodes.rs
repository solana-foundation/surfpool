use std::{
    collections::BTreeMap,
    sync::{Arc, RwLock},
};

use jsonrpc_core::{BoxFuture, Error, Result, futures::future};
use jsonrpc_derive::rpc;
use solana_account::Account;
use solana_client::rpc_response::{RpcLogsResponse, RpcResponseContext};
use solana_clock::Slot;
use solana_commitment_config::CommitmentConfig;
use solana_epoch_info::EpochInfo;
use solana_program_option::COption;
use solana_rpc_client_api::response::Response as RpcResponse;
use solana_system_interface::program as system_program;
use spl_associated_token_account_interface::address::get_associated_token_address_with_program_id;
use surfpool_types::{
    AccountSnapshot, CheatcodeControlConfig, CheatcodeFilter, ClockCommand, ExportSnapshotConfig,
    GetStreamedAccountsResponse, GetSurfnetInfoResponse, Idl, OfflineAccountConfig,
    ResetAccountConfig, RpcProfileResultConfig, Scenario, SimnetCommand, StreamAccountConfig,
    StreamAccountsEntry, UiKeyedProfileResult,
    types::{
        AccountUpdate, ConfidentialBalanceKeys, DeriveConfidentialKeysResponse,
        GetConfidentialBalanceResponse, MintUpdate, SetSomeAccount, SupplyUpdate,
        TokenAccountUpdate, UuidOrSignature,
    },
};

use super::{RunloopContext, SurfnetRpcContext};
use crate::{
    error::SurfpoolError,
    rpc::{
        State,
        utils::{decode_transaction, into_versioned_transaction, verify_pubkey, verify_pubkeys},
    },
    surfnet::{
        AccountSource, GetAccountResult, locker::SvmAccessContext,
        surfnet_lite_svm::reject_managed_sysvar, svm::AccountUpdatePolicy,
    },
    types::{
        MintAccount, TimeTravelConfig, TokenAccount, build_confidential_mint_data,
        build_confidential_token_account_data, decrypt_confidential_balances,
        derive_confidential_keys, mint_has_transfer_fee_config,
    },
};

pub trait AccountUpdateExt {
    fn is_full_account_data_ext(&self) -> bool;
    fn to_account_ext(&self) -> Result<Option<Account>>;
    fn apply_ext(self, account: &mut GetAccountResult) -> Result<()>;
    fn expect_hex_data_ext(&self) -> Result<Vec<u8>>;
}

impl AccountUpdateExt for AccountUpdate {
    fn is_full_account_data_ext(&self) -> bool {
        self.lamports.is_some()
            && self.owner.is_some()
            && self.executable.is_some()
            && self.rent_epoch.is_some()
            && self.data.is_some()
    }

    fn to_account_ext(&self) -> Result<Option<Account>> {
        if self.is_full_account_data_ext() {
            Ok(Some(Account {
                lamports: self.lamports.unwrap(),
                owner: verify_pubkey(&self.owner.clone().unwrap())?,
                executable: self.executable.unwrap(),
                rent_epoch: self.rent_epoch.unwrap(),
                data: self.expect_hex_data_ext()?,
            }))
        } else {
            Ok(None)
        }
    }

    fn apply_ext(self, account_result: &mut GetAccountResult) -> Result<()> {
        account_result.apply_update(|account| {
            if let Some(lamports) = self.lamports {
                account.lamports = lamports;
            }
            if let Some(owner) = &self.owner {
                account.owner = verify_pubkey(owner)?;
            }
            if let Some(executable) = self.executable {
                account.executable = executable;
            }
            if let Some(rent_epoch) = self.rent_epoch {
                account.rent_epoch = rent_epoch;
            }
            if self.data.is_some() {
                account.data = self.expect_hex_data_ext()?;
            }
            Ok(())
        })?;
        Ok(())
    }

    fn expect_hex_data_ext(&self) -> Result<Vec<u8>> {
        let data = self.data.as_ref().expect("missing expected data field");
        hex::decode(data)
            .map_err(|e| Error::invalid_params(format!("Invalid hex data provided: {}", e)))
    }
}

pub trait TokenAccountUpdateExt {
    fn apply(self, token_account: &mut TokenAccount) -> Result<()>;
}

impl TokenAccountUpdateExt for TokenAccountUpdate {
    /// Apply the update to the account
    fn apply(self, token_account: &mut TokenAccount) -> Result<()> {
        if let Some(amount) = self.amount {
            token_account.set_amount(amount);
        }
        if let Some(delegate) = self.delegate {
            match delegate {
                SetSomeAccount::Account(pubkey) => {
                    token_account.set_delegate(COption::Some(verify_pubkey(&pubkey)?));
                }
                SetSomeAccount::NoAccount => {
                    token_account.set_delegate(COption::None);
                }
            }
        }
        if let Some(state) = self.state {
            token_account.set_state_from_str(state.as_str())?;
        }
        if let Some(delegated_amount) = self.delegated_amount {
            token_account.set_delegated_amount(delegated_amount);
        }
        if let Some(close_authority) = self.close_authority {
            match close_authority {
                SetSomeAccount::Account(pubkey) => {
                    token_account.set_close_authority(COption::Some(verify_pubkey(&pubkey)?));
                }
                SetSomeAccount::NoAccount => {
                    token_account.set_close_authority(COption::None);
                }
            }
        }
        Ok(())
    }
}

pub trait MintUpdateExt {
    fn apply(self, mint: &mut MintAccount) -> Result<()>;
}

impl MintUpdateExt for MintUpdate {
    /// Apply the update to the mint's base fields
    fn apply(self, mint: &mut MintAccount) -> Result<()> {
        if let Some(decimals) = self.decimals {
            mint.set_decimals(decimals);
        }
        if let Some(mint_authority) = self.mint_authority {
            match mint_authority {
                SetSomeAccount::Account(pubkey) => {
                    mint.set_mint_authority(COption::Some(verify_pubkey(&pubkey)?));
                }
                SetSomeAccount::NoAccount => {
                    mint.set_mint_authority(COption::None);
                }
            }
        }
        if let Some(supply) = self.supply {
            mint.set_supply(supply);
        }
        Ok(())
    }
}

#[rpc]
pub trait SurfnetCheatcodes {
    type Metadata;

    /// A "cheat code" method for developers to set or update an account in Surfpool.
    ///
    /// This method allows developers to set or update the lamports, data, owner, executable status,
    /// and rent epoch of a given account.
    ///
    /// ## Parameters
    /// - `pubkey`: The public key of the account to be updated, as a base-58 encoded string.
    /// - `update`: The `AccountUpdate` struct containing the fields to update the account.
    ///
    /// ## Returns
    /// A `RpcResponse<()>` indicating whether the account update was successful.
    ///
    /// ## Example Request
    /// ```json
    /// {
    ///   "jsonrpc": "2.0",
    ///   "id": 1,
    ///   "method": "surfnet_setAccount",
    ///   "params": ["account_pubkey", {"lamports": 1000, "data": "base58string", "owner": "program_pubkey"}]
    /// }
    /// ```
    ///
    /// ## Example Response
    /// ```json
    /// {
    ///   "jsonrpc": "2.0",
    ///   "result": {},
    ///   "id": 1
    /// }
    /// ```
    ///
    /// # Notes
    /// This method is designed to help developers set or modify account properties within Surfpool.
    /// Developers can quickly test or update account attributes, such as lamports, program ownership, and executable status.
    ///
    /// The account is written directly, without a transaction, so Geyser plugins get no account
    /// update for it. WebSocket `accountSubscribe` and `programSubscribe` subscribers are notified.
    ///
    /// # See Also
    /// - `getAccount`, `getAccountInfo`, `getAccountBalance`
    #[rpc(meta, name = "surfnet_setAccount")]
    fn set_account(
        &self,
        meta: Self::Metadata,
        pubkey: String,
        update: AccountUpdate,
    ) -> BoxFuture<Result<RpcResponse<()>>>;

    /// Enables one or more Surfpool cheatcode RPC methods for the current session.
    ///
    /// This method allows developers to re-enable cheatcode methods that were previously disabled.
    /// Each cheatcode name must match a valid `surfnet_*` RPC method (e.g. `surfnet_setAccount`, `surfnet_timeTravel`).
    /// Methods locked with `surfnet_disableCheatcode` and `{"lockout": true}`
    /// (or at startup with `--lock-cheatcodes`) cannot be re-enabled; `"all"` re-enables everything else.
    ///
    /// ## Parameters
    /// - `cheatcodes`: A list of cheatcode method names to enable, as strings (e.g. `["surfnet_setAccount", "surfnet_timeTravel"]`).
    ///
    /// ## Returns
    /// A `RpcResponse<()>` indicating whether the enable operation was successful.
    ///
    /// ## Example Request
    /// ```json
    /// {
    ///   "jsonrpc": "2.0",
    ///   "id": 1,
    ///   "method": "surfnet_enableCheatcode",
    ///   "params": [["surfnet_setAccount", "surfnet_timeTravel"]]
    /// }
    /// ```
    ///
    /// ## Example Response
    /// ```json
    /// {
    ///   "jsonrpc": "2.0",
    ///   "result": {},
    ///   "id": 1
    /// }
    /// ```
    ///
    /// # Notes
    /// Invalid cheatcode names return an error. Use `surfnet_disableCheatcode` to disable methods and `surfnet_lockout` to allow disabling `surfnet_enableCheatcode` and `surfnet_disableCheatcode` themselves.
    ///
    /// # See Also
    /// - `surfnet_disableCheatcode`, `surfnet_disableAllCheatcodes`, `surfnet_lockout`
    #[rpc(meta, name = "surfnet_enableCheatcode")]
    fn enable_cheatcode(
        &self,
        meta: Self::Metadata,
        cheatcodes_filter: CheatcodeFilter,
    ) -> Result<RpcResponse<()>>;

    /// Disables Surfpool cheatcode RPC methods, optionally for good.
    ///
    /// Each name must be a `surfnet_*` method; `"all"` disables every one of them.
    ///
    /// With `{"lockout": true}`, the disabled methods are **locked**: they stay disabled for the
    /// life of the surfnet, and `surfnet_enableCheatcode` refuses to turn them back on, by name or
    /// with `"all"`. `"all"` with lockout locks the whole surfnet: `surfnet_enableCheatcode`, this
    /// method, `requestAirdrop`, the `snapshotSubscribe` WebSocket import, and the admin methods that stop it or load plugins (`exit`,
    /// `loadPlugin`, `reloadPlugin`, `unloadPlugin`), so it behaves like a plain validator RPC
    /// from then on. Stop a locked surfnet through its process, not `surfpool stop`.
    /// Without lockout, `surfnet_enableCheatcode` and `surfnet_disableCheatcode` cannot be disabled.
    ///
    /// To lock cheatcodes before any client connects, start the surfnet with
    /// `surfpool start --lock-cheatcodes` or `SurfnetBuilder::lock_cheatcodes`.
    ///
    /// ## Parameters
    /// - `cheatcodes`: `"all"`, or a list of method names (e.g. `["surfnet_setAccount"]`).
    /// - `config` (optional): `{"lockout": true}` to lock the methods.
    ///
    /// ## Returns
    /// A `RpcResponse<()>` indicating whether the disable operation was successful.
    ///
    /// ## Example Request
    /// ```json
    /// {
    ///   "jsonrpc": "2.0",
    ///   "id": 1,
    ///   "method": "surfnet_disableCheatcode",
    ///   "params": ["all", { "lockout": true }]
    /// }
    /// ```
    ///
    /// ## Example Response
    /// ```json
    /// {
    ///   "jsonrpc": "2.0",
    ///   "result": {},
    ///   "id": 1
    /// }
    /// ```
    ///
    /// # See Also
    /// - `surfnet_enableCheatcode`
    #[rpc(meta, name = "surfnet_disableCheatcode")]
    fn disable_cheatcode(
        &self,
        meta: Self::Metadata,
        cheatcodes_filter: CheatcodeFilter,
        lockout: Option<CheatcodeControlConfig>,
    ) -> Result<RpcResponse<()>>;

    /// A "cheat code" method for developers to set or update a token account in Surfpool.
    ///
    /// This method allows developers to set or update various properties of a token account,
    /// including the token amount, delegate, state, delegated amount, and close authority.
    ///
    /// ## Parameters
    /// - `owner`: The base-58 encoded public key of the token account's owner.
    /// - `mint`: The base-58 encoded public key of the token mint (e.g., the token type).
    /// - `update`: A `TokenAccountUpdate` with the fields to set (all optional):
    ///   - `amount` (u64): the public (non-confidential) token balance.
    ///   - `delegate` / `closeAuthority`: a base-58 pubkey, or the string `"null"` to clear it.
    ///   - `delegatedAmount` (u64), `state` (`"initialized"` | `"frozen"` | `"uninitialized"`).
    ///   - `confidential`: configure the Token-2022 confidential-transfer extension
    ///     (Token-2022 only) — see "Confidential transfers" below.
    /// - `token_program`: The optional base-58 encoded address of the token program (defaults to the system token program).
    ///
    /// ## Returns
    /// A `RpcResponse<()>` indicating whether the token account update was successful.
    ///
    /// ## Example Request
    /// ```json
    /// {
    ///   "jsonrpc": "2.0",
    ///   "id": 1,
    ///   "method": "surfnet_setTokenAccount",
    ///   "params": ["owner_pubkey", "mint_pubkey", {"amount": 1000, "state": "initialized"}]
    /// }
    /// ```
    ///
    /// ## Example Response
    /// ```json
    /// {
    ///   "jsonrpc": "2.0",
    ///   "result": {},
    ///   "id": 1
    /// }
    /// ```
    ///
    /// ## Confidential transfers (Token-2022)
    /// When `update.confidential` is set, the account is (re)built with the
    /// Token-2022 `ConfidentialTransferAccount` extension — configured, approved,
    /// and optionally pre-funded — so tests skip the real multi-transaction
    /// `ConfigureAccount → Deposit → ApplyPendingBalance` flow. The companion
    /// `ConfidentialTransferFeeAmount` extension is added automatically when the
    /// mint has a transfer-fee config. Requires the Token-2022 program.
    ///
    /// `confidential` fields:
    /// - `elgamalPubkey` (required): the owner's ElGamal public key (base58/base64,
    ///   32 bytes); confidential amounts are encrypted to this key.
    /// - `aesKey` (required): the owner's AES key (base58/base64, 16 bytes); produces
    ///   the owner-decryptable available balance — `encrypt(0)` for a zero balance.
    /// - `amount` (u64, default 0): confidential available balance to fund.
    /// - `approved` (bool, default true), `allowConfidentialCredits` (default true),
    ///   `allowNonConfidentialCredits` (default true),
    ///   `maximumPendingBalanceCreditCounter` (u64, default 65536).
    ///
    /// Both keys are derived deterministically from the owner's wallet signature, so
    /// the caller (who holds the keypair) derives and passes them in. `amount`/`aesKey`
    /// fund the owner-readable side; only `elgamalPubkey` is needed to encrypt the
    /// authoritative ElGamal balance.
    ///
    /// ### Example Request (configure + fund a confidential account)
    /// ```json
    /// {
    ///   "jsonrpc": "2.0",
    ///   "id": 1,
    ///   "method": "surfnet_setTokenAccount",
    ///   "params": [
    ///     "owner_pubkey",
    ///     "mint_pubkey",
    ///     { "confidential": {
    ///         "elgamalPubkey": "<base58, 32 bytes>",
    ///         "aesKey": "<base58, 16 bytes>",
    ///         "amount": 100000000,
    ///         "approved": true
    ///     } },
    ///     "TokenzQdBNbLqP5VEhdkAS6EPFLC1PHnBqCXEpPxuEb"
    ///   ]
    /// }
    /// ```
    ///
    /// # Notes
    /// This method is designed to help developers quickly test or modify token account properties in Surfpool.
    /// Developers can update attributes such as token amounts, delegates, and authorities for specific token accounts.
    ///
    /// The token account is written directly, without a transaction, so Geyser plugins get no
    /// account update for it. WebSocket `accountSubscribe` and `programSubscribe` subscribers are notified.
    ///
    /// # See Also
    /// - `getTokenAccountInfo`, `getTokenAccountBalance`, `getTokenAccountDelegate`
    #[rpc(meta, name = "surfnet_setTokenAccount")]
    fn set_token_account(
        &self,
        meta: Self::Metadata,
        owner: String,
        mint: String,
        update: TokenAccountUpdate,
        token_program: Option<String>,
    ) -> BoxFuture<Result<RpcResponse<()>>>;

    /// A "cheat code" method for developers to set or update a token mint in Surfpool.
    ///
    /// The mint is created when it does not exist yet; fields left out keep their
    /// current value.
    ///
    /// ## Parameters
    /// - `mint`: The public key of the mint, as a base-58 encoded string.
    /// - `update`: The `MintUpdate` struct containing the optional fields to update:
    ///   - `decimals` (u8), `supply` (u64)
    ///   - `mintAuthority`: a base58 pubkey, or the literal string "null" to clear it
    ///   - `confidential`: writes the Token-2022 `ConfidentialTransferMint` extension
    ///     (`authority`, `auditorElgamalPubkey`, `autoApproveNewAccounts`, default
    ///     true), producing the confidential-capable mint `surfnet_setTokenAccount`'s
    ///     `confidential` path needs. Requires `token_program` to be Token-2022, and
    ///     merges onto an existing extension, so any other extension the mint carried is
    ///     kept. Without it, an existing mint's extension bytes are preserved.
    ///   - The account keeps its lamports, topped up to the rent floor of its new size.
    /// - `token_program`: Optional token program id, defaulting to an existing mint's owner,
    ///   or the SPL Token program for a new mint. Refused when it differs from the owner.
    ///
    /// ## Returns
    /// A `RpcResponse<()>` indicating whether the mint update was successful.
    ///
    /// ### Example Request (a confidential mint with an auditor)
    /// ```json
    /// {
    ///   "jsonrpc": "2.0",
    ///   "id": 1,
    ///   "method": "surfnet_setMint",
    ///   "params": [
    ///     "mint_pubkey",
    ///     { "decimals": 6, "confidential": {
    ///         "authority": "authority_pubkey",
    ///         "auditorElgamalPubkey": "<base58, 32 bytes>"
    ///     } },
    ///     "TokenzQdBNbLqP5VEhdkAS6EPFLC1PHnBqCXEpPxuEb"
    ///   ]
    /// }
    /// ```
    ///
    /// # See Also
    /// - `surfnet_setTokenAccount`, `surfnet_getConfidentialBalance`
    #[rpc(meta, name = "surfnet_setMint")]
    fn set_mint(
        &self,
        meta: Self::Metadata,
        mint: String,
        update: MintUpdate,
        token_program: Option<String>,
    ) -> BoxFuture<Result<RpcResponse<()>>>;

    #[rpc(meta, name = "surfnet_cloneProgramAccount")]
    fn clone_program_account(
        &self,
        meta: Self::Metadata,
        source_program_id: String,
        destination_program_id: String,
    ) -> BoxFuture<Result<RpcResponse<()>>>;

    /// Estimates the compute units that a given transaction will consume.
    ///
    /// This method simulates the transaction without committing its state changes
    /// and returns an estimation of the compute units used, along with logs and
    /// potential errors.
    ///
    /// ## Parameters
    /// - `transaction_data`: A base64 encoded string of the `VersionedTransaction`.
    /// - `tag`: An optional tag for the transaction.
    /// - `encoding`: An optional encoding for returned account data.
    ///
    /// ## Returns
    /// A `RpcResponse<ProfileResult>` containing the estimation details and a snapshot of the accounts before and after execution.
    ///
    /// ## Example Request
    /// ```json
    /// {
    ///   "jsonrpc": "2.0",
    ///   "id": 1,
    ///   "method": "surfnet_profileTransaction",
    ///   "params": ["base64_encoded_transaction_string", "optional_tag"]
    /// }
    /// ```
    #[rpc(meta, name = "surfnet_profileTransaction")]
    fn profile_transaction(
        &self,
        meta: Self::Metadata,
        transaction_data: String, // Base64 encoded VersionedTransaction
        tag: Option<String>,      // Optional tag for the transaction
        config: Option<RpcProfileResultConfig>,
    ) -> BoxFuture<Result<RpcResponse<UiKeyedProfileResult>>>;

    /// Retrieves all profiling results for a given tag.
    ///
    /// ## Parameters
    /// - `tag`: The tag to retrieve profiling results for.
    ///
    /// ## Returns
    /// A `RpcResponse<Vec<ProfileResult>>` containing the profiling results.
    #[rpc(meta, name = "surfnet_getProfileResultsByTag")]
    fn get_profile_results_by_tag(
        &self,
        meta: Self::Metadata,
        tag: String,
        config: Option<RpcProfileResultConfig>,
    ) -> Result<RpcResponse<Option<Vec<UiKeyedProfileResult>>>>;

    /// A "cheat code" method for developers to set or update the network supply information in Surfpool.
    ///
    /// This method allows developers to configure the total supply, circulating supply,
    /// non-circulating supply, and non-circulating accounts list that will be returned
    /// by the `getSupply` RPC method.
    ///
    /// ## Parameters
    /// - `update`: The `SupplyUpdate` struct containing the optional fields to update:
    ///   - `total`: Optional total supply in lamports
    ///   - `circulating`: Optional circulating supply in lamports
    ///   - `non_circulating`: Optional non-circulating supply in lamports
    ///   - `non_circulating_accounts`: Optional list of non-circulating account addresses
    ///
    /// ## Returns
    /// A `RpcResponse<()>` indicating whether the supply update was successful.
    ///
    /// ## Example Request
    /// ```json
    /// {
    ///   "jsonrpc": "2.0",
    ///   "id": 1,
    ///   "method": "surfnet_setSupply",
    ///   "params": [{
    ///     "total": 1000000000000000,
    ///     "circulating": 800000000000000,
    ///     "non_circulating": 200000000000000,
    ///     "non_circulating_accounts": ["Account1...", "Account2..."]
    ///   }]
    /// }
    /// ```
    ///
    /// ## Example Response
    /// ```json
    /// {
    ///   "jsonrpc": "2.0",
    ///   "result": {},
    ///   "id": 1
    /// }
    /// ```
    ///
    /// # Notes
    /// This method is designed to help developers test supply-related functionality by
    /// allowing them to configure the values returned by `getSupply` without needing
    /// to connect to a real network or manipulate actual token supplies.
    ///
    /// # See Also
    /// - `getSupply`
    #[rpc(meta, name = "surfnet_setSupply")]
    fn set_supply(
        &self,
        meta: Self::Metadata,
        update: SupplyUpdate,
    ) -> BoxFuture<Result<RpcResponse<()>>>;

    /// A cheat code to set the upgrade authority of a program's ProgramData account.
    ///
    /// This method allows developers to directly patch the upgrade authority of a program's ProgramData account.
    ///
    /// ## Parameters
    /// - `program_id`: The base-58 encoded public key of the program.
    /// - `new_authority`: The base-58 encoded public key of the new authority. If omitted, the program will have no upgrade authority.
    ///
    /// ## Returns
    /// A `RpcResponse<()>` indicating whether the authority update was successful.
    ///
    /// ## Example Request
    /// ```json
    /// {
    ///   "jsonrpc": "2.0",
    ///   "id": 1,
    ///   "method": "surfnet_setProgramAuthority",
    ///   "params": [
    ///     "PROGRAM_ID_BASE58",
    ///     "NEW_AUTHORITY_BASE58"
    ///   ]
    /// }
    /// ```
    ///
    /// ## Example Response
    /// ```json
    /// {
    ///   "jsonrpc": "2.0",
    ///   "result": {},
    ///   "id": 1
    /// }
    /// ```
    #[rpc(meta, name = "surfnet_setProgramAuthority")]
    fn set_program_authority(
        &self,
        meta: Self::Metadata,
        program_id_str: String,
        new_authority_str: Option<String>,
    ) -> BoxFuture<Result<RpcResponse<()>>>;

    /// A cheat code to get the transaction profile for a given signature or UUID.
    ///
    /// ## Parameters
    /// - `signature_or_uuid`: The transaction signature (as a base-58 string) or a UUID (as a string) for which to retrieve the profile.
    ///
    /// ## Returns
    /// A `RpcResponse<Option<ProfileResult>>` containing the transaction profile if found, or `None` if not found.
    ///
    /// ## Example Request
    /// ```json
    /// {
    ///   "jsonrpc": "2.0",
    ///   "id": 1,
    ///   "method": "surfnet_getTransactionProfile",
    ///   "params": [
    ///     "5Nf3...TxSignatureOrUuidHere"
    ///   ]
    /// }
    /// ```
    ///
    /// ## Example Response
    /// ```json
    /// {
    ///   "jsonrpc": "2.0",
    ///   "context": {
    ///     "slot": 355684457,
    ///     "apiVersion": "2.2.2"
    ///   },
    ///   "value": { /* ...ProfileResult object... */ },
    ///   "id": 1
    /// }
    /// ```
    #[rpc(meta, name = "surfnet_getTransactionProfile")]
    fn get_transaction_profile(
        &self,
        meta: Self::Metadata,
        signature_or_uuid: UuidOrSignature,
        config: Option<RpcProfileResultConfig>,
    ) -> Result<RpcResponse<Option<UiKeyedProfileResult>>>;

    /// A cheat code to register an IDL for a given program in memory.
    ///
    /// ## Parameters
    /// - `idl`: The full IDL object to be registered in memory. The `address` field should match the program's public key.
    /// - `slot` (optional): The slot at which to register the IDL. If omitted, uses the latest slot.
    ///
    /// ## Returns
    /// A `RpcResponse<()>` indicating whether the IDL registration was successful.
    ///
    /// ## Example Request (with slot)
    /// ```json
    /// {
    ///   "jsonrpc": "2.0",
    ///   "id": 1,
    ///   "method": "surfnet_registerIdl",
    ///   "params": [
    ///     {
    ///       "address": "4EXSeLGxVBpAZwq7vm6evLdewpcvE2H56fpqL2pPiLFa",
    ///       "metadata": {
    ///         "name": "test",
    ///         "version": "0.1.0",
    ///         "spec": "0.1.0",
    ///         "description": "Created with Anchor"
    ///       },
    ///       "instructions": [
    ///         {
    ///           "name": "initialize",
    ///           "discriminator": [175,175,109,31,13,152,155,237],
    ///           "accounts": [],
    ///           "args": []
    ///         }
    ///       ],
    ///       "accounts": [],
    ///       "types": [],
    ///       "events": [],
    ///       "errors": [],
    ///       "constants": [],
    ///       "state": null
    ///     },
    ///     355684457
    ///   ]
    /// }
    /// ```
    /// ## Example Request (without slot)
    /// ```json
    /// {
    ///   "jsonrpc": "2.0",
    ///   "id": 1,
    ///   "method": "surfnet_registerIdl",
    ///   "params": [
    ///     {
    ///       "address": "4EXSeLGxVBpAZwq7vm6evLdewpcvE2H56fpqL2pPiLFa",
    ///       "metadata": {
    ///         "name": "test",
    ///         "version": "0.1.0",
    ///         "spec": "0.1.0",
    ///         "description": "Created with Anchor"
    ///       },
    ///       "instructions": [
    ///         {
    ///           "name": "initialize",
    ///           "discriminator": [175,175,109,31,13,152,155,237],
    ///           "accounts": [],
    ///           "args": []
    ///         }
    ///       ],
    ///       "accounts": [],
    ///       "types": [],
    ///       "events": [],
    ///       "errors": [],
    ///       "constants": [],
    ///       "state": null
    ///     }
    ///   ]
    /// }
    /// ```
    ///
    /// ## Example Response
    /// ```json
    /// {
    ///   "jsonrpc": "2.0",
    ///   "context": {
    ///     "slot": 355684457,
    ///     "apiVersion": "2.2.2"
    ///   },
    ///   "value": null,
    ///   "id": 1
    /// }
    /// ```
    #[rpc(meta, name = "surfnet_registerIdl")]
    fn register_idl(
        &self,
        meta: Self::Metadata,
        idl: Idl,
        slot: Option<Slot>,
    ) -> Result<RpcResponse<()>>;

    /// A cheat code to get the registered IDL for a given program ID.
    ///
    /// ## Parameters
    /// - `program_id`: The base-58 encoded public key of the program whose IDL is being requested.
    /// - `slot` (optional): The slot at which to query the IDL. If omitted, uses the latest slot.
    ///
    /// ## Returns
    /// A `RpcResponse<Option<Idl>>` containing the IDL if it exists, or `None` if not found.
    ///
    /// ## Example Request (with slot)
    /// ```json
    /// {
    ///   "jsonrpc": "2.0",
    ///   "id": 1,
    ///   "method": "surfnet_getIdl",
    ///   "params": [
    ///     "4EXSeLGxVBpAZwq7vm6evLdewpcvE2H56fpqL2pPiLFa",
    ///     355684457
    ///   ]
    /// }
    /// ```
    /// ## Example Request (without slot)
    /// ```json
    /// {
    ///   "jsonrpc": "2.0",
    ///   "id": 1,
    ///   "method": "surfnet_getIdl",
    ///   "params": [
    ///     "4EXSeLGxVBpAZwq7vm6evLdewpcvE2H56fpqL2pPiLFa"
    ///   ]
    /// }
    /// ```
    ///
    /// ## Example Response
    /// ```json
    /// {
    ///   "jsonrpc": "2.0",
    ///   "context": {
    ///     "slot": 355684457,
    ///     "apiVersion": "2.2.2"
    ///   },
    ///   "value": { /* ...IDL object... */ },
    ///   "id": 1
    /// }
    /// ```
    #[rpc(meta, name = "surfnet_getActiveIdl")]
    fn get_idl(
        &self,
        meta: Self::Metadata,
        program_id: String,
        slot: Option<Slot>,
    ) -> Result<RpcResponse<Option<Idl>>>;

    /// A cheat code to get the last 50 local signatures from the local network.
    /// ## Example Request
    /// ```json
    /// {
    ///   "jsonrpc": "2.0",
    ///   "id": 1,
    ///   "method": "surfnet_getLocalSignatures",
    ///   "params": [ { "limit": 50 } ]
    /// }
    ///
    /// ## Example Response
    /// ```json
    /// {
    ///   "jsonrpc": "2.0",
    ///   "result": {
    ///     "signature": String,
    ///     "err": Option<TransactionError>,
    ///     "slot": u64,
    ///   },
    ///   "id": 1
    /// }
    #[rpc(meta, name = "surfnet_getLocalSignatures")]
    fn get_local_signatures(
        &self,
        meta: Self::Metadata,
        limit: Option<u64>,
    ) -> BoxFuture<Result<RpcResponse<Vec<RpcLogsResponse>>>>;

    /// A cheat code to jump forward in time on the local network. The clock only moves
    /// forward: a target in the past is rejected.
    /// Useful for testing epoch-based or time-sensitive logic.
    ///
    /// ## Parameters
    /// - `config` (optional): A `TimeTravelConfig` specifying how to modify the clock:
    ///   - `absoluteTimestamp(u64)`: Moves time to the specified UNIX timestamp in
    ///     **milliseconds** (like JavaScript `Date.now()`). Note that the `Clock` sysvar
    ///     programs read is in seconds, so a value taken from it must be multiplied by 1000.
    ///   - `absoluteSlot(u64)`: Moves to the specified absolute slot.
    ///   - `absoluteSlotAt { slot, timestamp }`: Moves to the specified absolute slot at the
    ///     specified UNIX timestamp in **milliseconds**, instead of the time the slot time
    ///     extrapolates (e.g. to stand in for mainnet at its current slot and time).
    ///   - `absoluteEpoch(u64)`: Advances time to the specified epoch (each epoch = 432,000 slots).
    ///
    /// ## Returns
    /// An `EpochInfo` object reflecting the updated clock state.
    ///
    /// ## Example Request
    /// ```json
    /// {
    ///   "jsonrpc": "2.0",
    ///   "id": 1,
    ///   "method": "surfnet_timeTravel",
    ///   "params": [ { "absoluteSlot": 512 } ]
    /// }
    /// ```
    ///
    /// ## Example Response
    /// ```json
    /// {
    ///   "jsonrpc": "2.0",
    ///   "result": {
    ///     "epoch": 512,
    ///     "slotIndex": 0,
    ///     "slotsInEpoch": 432000,
    ///     "absoluteSlot": 221184000,
    ///     "blockHeight": 650000000,
    ///     "transactionCount": 923472834
    ///   },
    ///   "id": 1
    /// }
    #[rpc(meta, name = "surfnet_timeTravel")]
    fn time_travel(
        &self,
        meta: Self::Metadata,
        config: Option<TimeTravelConfig>,
    ) -> Result<EpochInfo>;

    /// A cheat code to freeze the Surfnet clock on the local network.
    /// All time progression halts until resumed.
    ///
    /// ## Returns
    /// An `EpochInfo` object showing the current clock state at the moment of pause.
    ///
    /// ## Example Request
    /// ```json
    /// {
    ///   "jsonrpc": "2.0",
    ///   "id": 1,
    ///   "method": "surfnet_pauseClock",
    ///   "params": []
    /// }
    /// ```
    ///
    /// ## Example Response
    /// ```json
    /// {
    ///   "jsonrpc": "2.0",
    ///   "result": {
    ///     "epoch": 512,
    ///     "slotIndex": 0,
    ///     "slotsInEpoch": 432000,
    ///     "absoluteSlot": 221184000,
    ///     "blockHeight": 650000000,
    ///     "transactionCount": 923472834
    ///   },
    ///   "id": 1
    /// }
    /// ```
    #[rpc(meta, name = "surfnet_pauseClock")]
    fn pause_clock(&self, meta: Self::Metadata) -> Result<EpochInfo>;

    /// A cheat code to resume Solana clock progression after it was paused.
    /// The validator will start producing new slots again.
    ///
    /// ## Parameters
    ///
    /// ## Returns
    /// An `EpochInfo` object reflecting the resumed clock state.
    ///
    /// ## Example Request
    /// ```json
    /// {
    ///   "jsonrpc": "2.0",
    ///   "id": 1,
    ///   "method": "surfnet_resumeClock",
    ///   "params": []
    /// }
    /// ```
    ///
    /// ## Example Response
    /// ```json
    /// {
    ///   "jsonrpc": "2.0",
    ///   "result": {
    ///     "epoch": 512,
    ///     "slotIndex": 0,
    ///     "slotsInEpoch": 432000,
    ///     "absoluteSlot": 221184000,
    ///     "blockHeight": 650000000,
    ///     "transactionCount": 923472834
    ///   },
    ///   "id": 1
    /// }
    /// ```
    #[rpc(meta, name = "surfnet_resumeClock")]
    fn resume_clock(&self, meta: Self::Metadata) -> Result<EpochInfo>;

    /// A cheat code to reset an account on the local network.
    ///
    /// ## Parameters
    /// - `pubkey_str`: The base-58 encoded public key of the account to reset.
    /// - `config`: A `ResetAccountConfig` specifying how to reset the account. If omitted, the account will be reset without cascading to owned accounts.
    ///
    /// ## Returns
    /// An `RpcResponse<()>` indicating whether the account reset was successful.
    ///
    /// ## Example Request
    /// ```json
    /// {
    ///   "jsonrpc": "2.0",
    ///   "id": 1,
    ///   "method": "surfnet_resetAccount",
    ///   "params": [ "4EXSeLGxVBpAZwq7vm6evLdewpcvE2H56fpqL2pPiLFa", { "includeOwnedAccounts": true } ]
    /// }
    /// ```
    ///
    /// ## Example Response
    /// ```json
    /// {
    ///   "jsonrpc": "2.0",
    ///   "result": {
    ///     "context": {
    ///       "slot": 123456789,
    ///       "apiVersion": "2.3.8"
    ///     },
    ///     "value": null
    ///   },
    ///   "id": 1
    /// }
    /// ```
    #[rpc(meta, name = "surfnet_resetAccount")]
    fn reset_account(
        &self,
        meta: Self::Metadata,
        pubkey_str: String,
        config: Option<ResetAccountConfig>,
    ) -> Result<RpcResponse<()>>;

    /// A cheat code to reset a network.
    ///
    /// ## Returns
    /// An `RpcResponse<()>` indicating whether the network reset was successful.
    ///
    /// ## Example Request
    /// ```json
    /// {
    ///   "jsonrpc": "2.0",
    ///   "id": 1,
    ///   "method": "surfnet_resetNetwork",    /// }
    /// ```
    ///
    /// ## Example Response
    /// ```json
    /// {
    ///   "jsonrpc": "2.0",
    ///   "result": {
    ///     "context": {
    ///       "slot": 123456789,
    ///       "apiVersion": "2.3.8"
    ///     },
    ///     "value": null    ///   },
    ///   "id": 1
    /// }
    /// ```
    ///

    #[rpc(meta, name = "surfnet_resetNetwork")]
    fn reset_network(&self, meta: Self::Metadata) -> BoxFuture<Result<RpcResponse<()>>>;

    /// A cheat code to prevent an account from being downloaded from the remote RPC.
    ///
    /// ## Parameters
    /// - `pubkey_str`: The base-58 encoded public key of the account/program to block.
    /// - `config`: A `OfflineAccountConfig` specifying whether to also mark accounts offline
    ///   owned by this pubkey. If omitted, only the account itself is marked offline.
    ///
    /// ## Returns
    /// An `RpcResponse<()>` indicating whether the download block registration was successful.
    ///
    /// ## Example Request
    /// ```json
    /// {
    ///   "jsonrpc": "2.0",
    ///   "id": 1,
    ///   "method": "surfnet_offlineAccount",
    ///   "params": [ "4EXSeLGxVBpAZwq7vm6evLdewpcvE2H56fpqL2pPiLFa", { "includeOwnedAccounts": true } ]
    /// }
    /// ```
    ///
    /// ## Example Response
    /// ```json
    /// {
    ///   "jsonrpc": "2.0",
    ///   "result": {
    ///     "context": {
    ///       "slot": 123456789,
    ///       "apiVersion": "2.3.8"
    ///     },
    ///     "value": null
    ///   },
    ///   "id": 1
    /// }
    /// ```
    #[rpc(meta, name = "surfnet_offlineAccount")]
    fn offline_account(
        &self,
        meta: Self::Metadata,
        pubkey_str: String,
        config: Option<OfflineAccountConfig>,
    ) -> BoxFuture<Result<RpcResponse<()>>>;

    /// A cheat code to export a snapshot of all accounts in the Surfnet SVM.
    ///
    /// This method retrieves the current state of all accounts stored in the Surfnet Virtual Machine (SVM)
    /// and returns them as a mapping of account public keys to their respective account snapshots.
    ///
    /// ## Parameters
    /// - `config`: An optional `ExportSnapshotConfig` to customize the export behavior. The config fields are:
    ///     - `includeParsedAccounts`: If true, includes parsed account data in the snapshot.
    ///     - `filter`: An optional filter config to limit which accounts are included in the snapshot. Fields include:
    ///         - `includeProgramAccounts`: A boolean indicating whether to include program accounts.
    ///         - `includeAccounts`: A list of specific account public keys to include. Pubkeys listed here bypass `excludeSysvars` and `excludeFeatureGates`.
    ///         - `excludeAccounts`: A list of specific account public keys to exclude. Takes precedence over `includeAccounts`.
    ///         - `excludeSysvars`: If true, omit accounts owned by the sysvar program.
    ///         - `excludeFeatureGates`: If true, omit accounts whose pubkey is a known agave feature gate (per the `agave_feature_set::FEATURE_NAMES` set compiled into this binary).
    ///     - `scope`: An optional scope to limit the accounts included in the snapshot. Options include:
    ///         - `network`: Includes all accounts in the network.
    ///         - `preTransaction`: Only includes accounts touched by the given transaction.
    ///
    ///
    /// ## Returns
    /// An `RpcResponse<BTreeMap<String, AccountSnapshot>>` containing the exported account snapshots.
    ///
    /// The keys of the map are the base-58 encoded public keys of the accounts,
    /// and the values are the corresponding `AccountSnapshot` objects.
    ///
    /// ## Example Request
    /// ```json
    /// {
    ///   "jsonrpc": "2.0",
    ///   "id": 1,
    ///   "method": "surfnet_exportSnapshot"
    /// }
    /// ```
    ///
    /// ## Example Response
    /// ```json
    /// {
    ///   "jsonrpc": "2.0",
    ///   "result": {
    ///     "4EXSeLGxVBpAZwq7vm6evLdewpcvE2H56fpqL2pPiLFa": {
    ///       "lamports": 1000000,
    ///       "owner": "11111111111111111111111111111111",
    ///       "executable": false,
    ///       "rent_epoch": 0,
    ///       "data": "base64_encoded_data_string"
    ///     },
    ///     "AnotherAccountPubkeyBase58": {
    ///       "lamports": 500000,
    ///       "owner": "TokenkegQfeZyiNwAJbNbGKPFXCWuBvf9Ss623VQ5DA",
    ///       "executable": false,
    ///       "rent_epoch": 0,
    ///       "data": "base64_encoded_data_string"
    ///     }
    ///   },
    ///   "id": 1
    /// }
    /// ```
    ///
    #[rpc(meta, name = "surfnet_exportSnapshot")]
    fn export_snapshot(
        &self,
        meta: Self::Metadata,
        config: Option<ExportSnapshotConfig>,
    ) -> Result<RpcResponse<BTreeMap<String, AccountSnapshot>>>;

    /// A cheat code to simulate account streaming.
    /// When a transaction is processed, the accounts that are accessed are downloaded from the datasource and cached in the SVM.
    /// With this method, you can simulate the streaming of accounts by providing a pubkey.
    ///
    /// ## Parameters
    /// - `pubkey_str`: The base-58 encoded public key of the account to stream.
    /// - `config`: A `StreamAccountConfig` specifying how to stream the account. If omitted, the account will be streamed without cascading to owned accounts.
    ///
    /// ## Returns
    /// An `RpcResponse<()>` indicating whether the account stream registration was successful.
    ///
    /// ## Example Request
    /// ```json
    /// {
    ///   "jsonrpc": "2.0",
    ///   "id": 1,
    ///   "method": "surfnet_streamAccount",
    ///   "params": [ "4EXSeLGxVBpAZwq7vm6evLdewpcvE2H56fpqL2pPiLFa", { "includeOwnedAccounts": true } ]
    /// }
    /// ```
    ///
    /// ## Example Response
    /// ```json
    /// {
    ///   "jsonrpc": "2.0",
    ///   "result": {
    ///     "context": {
    ///       "slot": 123456789,
    ///       "apiVersion": "2.3.8"
    ///     },
    ///     "value": null
    ///   },
    ///   "id": 1
    /// }
    /// ```
    #[rpc(meta, name = "surfnet_streamAccount")]
    fn stream_account(
        &self,
        meta: Self::Metadata,
        pubkey_str: String,
        config: Option<StreamAccountConfig>,
    ) -> Result<RpcResponse<()>>;

    /// A cheat code to simulate account streaming for multiple accounts at once.
    /// When a transaction is processed, the accounts that are accessed are downloaded from the datasource and cached in the SVM.
    /// With this method, you can simulate the streaming of multiple accounts by providing a list of entries.
    ///
    /// ## Parameters
    /// - `accounts`: A list of `StreamAccountsEntry` objects, each containing a `pubkey` (base-58 encoded) and an optional `includeOwnedAccounts` boolean.
    ///
    /// ## Returns
    /// An `RpcResponse<()>` indicating whether the account stream registrations were successful.
    ///
    /// ## Example Request
    /// ```json
    /// {
    ///   "jsonrpc": "2.0",
    ///   "id": 1,
    ///   "method": "surfnet_streamAccounts",
    ///   "params": [
    ///     [
    ///       { "pubkey": "4EXSeLGxVBpAZwq7vm6evLdewpcvE2H56fpqL2pPiLFa", "includeOwnedAccounts": true },
    ///       { "pubkey": "7nYBm5mk15oDNewVjNFmEqJ9VgMvT4F74UVoeYDCpScd" }
    ///     ]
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
    ///       "slot": 123456789,
    ///       "apiVersion": "2.3.8"
    ///     },
    ///     "value": null
    ///   },
    ///   "id": 1
    /// }
    /// ```
    #[rpc(meta, name = "surfnet_streamAccounts")]
    fn stream_accounts(
        &self,
        meta: Self::Metadata,
        accounts: Vec<StreamAccountsEntry>,
    ) -> Result<RpcResponse<()>>;

    /// A cheat code to retrieve the streamed accounts.
    /// When a transaction is processed, the accounts that are accessed are downloaded from the datasource and cached in the SVM.
    /// With this method, you can simulate the streaming of accounts by providing a pubkey.
    ///
    /// ## Parameters
    ///
    /// ## Returns
    /// An `RpcResponse<()>` indicating whether the account stream registration was successful.
    ///
    /// ## Example Request
    /// ```json
    /// {
    ///   "jsonrpc": "2.0",
    ///   "id": 1,
    ///   "method": "surfnet_getStreamedAccounts",
    ///   "params": []
    /// }
    /// ```
    ///
    /// ## Example Response
    /// ```json
    /// {
    ///   "jsonrpc": "2.0",
    ///   "result": {
    ///     "context": {
    ///       "slot": 123456789,
    ///       "apiVersion": "2.3.8"
    ///     },
    ///     "value": [
    ///       "4EXSeLGxVBpAZwq7vm6evLdewpcvE2H56fpqL2pPiLFa"
    ///     ]
    ///    },
    ///   "id": 1
    /// }
    /// ```
    #[rpc(meta, name = "surfnet_getStreamedAccounts")]
    fn get_streamed_accounts(
        &self,
        meta: Self::Metadata,
    ) -> Result<RpcResponse<GetStreamedAccountsResponse>>;

    /// A cheat code to get Surfnet network information.
    ///
    /// ## Returns
    /// A `RpcResponse<GetSurfnetInfoResponse>` containing the Surfnet network information.
    ///
    /// ## Example Request
    /// ```json
    /// {
    ///   "jsonrpc": "2.0",
    ///   "id": 1,
    ///   "method": "surfnet_getSurfnetInfo"
    /// }
    /// ```
    ///
    /// ## Example Response
    /// ```json
    /// {
    ///   "jsonrpc": "2.0",
    ///   "result": {
    ///     "context": {
    ///       "slot": 369027326,
    ///       "apiVersion": "2.3.8"
    ///     },
    ///     "value": {
    ///       "runbookExecutions": [
    ///         {
    ///           "startedAt": 1758747828,
    ///           "completedAt": 1758747828,
    ///           "runbookId": "deployment"
    ///         }
    ///       ],
    ///       "startup": {
    ///         "phase": "ready",
    ///         "planSealed": true,
    ///         "tasks": [
    ///           {
    ///             "task": "remoteAccounts",
    ///             "state": "succeeded",
    ///             "error": null
    ///           }
    ///         ],
    ///         "error": null
    ///       }
    ///     }
    ///   },
    ///   "id": 1
    /// }
    /// ```
    ///
    #[rpc(meta, name = "surfnet_getSurfnetInfo")]
    fn get_surfnet_info(&self, meta: Self::Metadata)
    -> Result<RpcResponse<GetSurfnetInfoResponse>>;

    /// A cheat code to read the decrypted confidential-transfer balances of a Token-2022 token account.
    ///
    /// This is the read counterpart to `surfnet_setTokenAccount`'s `confidential` field: with both,
    /// a confidential-transfer test can set a balance up, act on it, and assert on the result without
    /// hand-rolling ElGamal/AES decryption client-side.
    ///
    /// ## Parameters
    /// - `token_account`: The base-58 encoded address of the token account to read.
    /// - `keys`: The owner's confidential secrets. At least one is required:
    ///   - `aesKey` (base58/base64, 16 bytes): decrypts the available balance.
    ///   - `elgamalSecretKey` (base58/base64, 32 bytes): decrypts the pending balance. This is the
    ///     ElGamal *secret* key, not the public key stored on the account.
    ///
    ///   `surfnet_deriveConfidentialKeys` returns both in the expected form.
    ///
    /// ## Returns
    /// A `RpcResponse<GetConfidentialBalanceResponse>` with the decrypted `available` and `pending`
    /// amounts (each `null` when the corresponding key was not supplied), plus the account's
    /// `pendingBalanceCreditCounter`: non-zero means an `ApplyPendingBalance` is still needed
    /// before the pending amount shows up in `available`.
    ///
    /// ## Example Request
    /// ```json
    /// {
    ///   "jsonrpc": "2.0",
    ///   "id": 1,
    ///   "method": "surfnet_getConfidentialBalance",
    ///   "params": [
    ///     "4EXSeLGxVBpAZwq7vm6evLdewpcvE2H56fpqL2pPiLFa",
    ///     {
    ///       "aesKey": "<base58, 16 bytes>",
    ///       "elgamalSecretKey": "<base58, 32 bytes>"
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
    ///       "slot": 123456789,
    ///       "apiVersion": "2.3.8"
    ///     },
    ///     "value": {
    ///       "available": 10,
    ///       "pending": 0,
    ///       "pendingBalanceCreditCounter": 0
    ///     }
    ///   },
    ///   "id": 1
    /// }
    /// ```
    ///
    /// # Notes
    /// Requires the Token-2022 program and an account carrying the confidential-transfer extension.
    #[rpc(meta, name = "surfnet_getConfidentialBalance")]
    fn get_confidential_balance(
        &self,
        meta: Self::Metadata,
        token_account: String,
        keys: ConfidentialBalanceKeys,
    ) -> BoxFuture<Result<RpcResponse<GetConfidentialBalanceResponse>>>;

    /// A cheat code to derive an owner's confidential-transfer keys from the owner's signature.
    ///
    /// The confidential cheatcodes take an `elgamalPubkey` and an `aesKey`, which a client would
    /// normally derive with an external confidential-transfer SDK. Deriving them here lets a test
    /// drive the whole confidential suite with no client-side crypto dependency.
    ///
    /// ## Parameters
    /// - `signature`: The owner's 64-byte signature over `"solana-conf-bal/v1"` followed by the
    ///   desired public seed (normally the token account address), base58 or base64 encoded.
    ///
    /// `solana_zk_sdk` derives both keys from this single signature using its canonical HKDF-SHA512
    /// derivation. Signing the message with the token account address as its seed scopes the keys
    /// to that account; the caller can use a different seed for per-wallet keying.
    ///
    /// ## Returns
    /// A `RpcResponse<DeriveConfidentialKeysResponse>` with base58 `elgamalPubkey` (for
    /// `surfnet_setTokenAccount`), `elgamalSecretKey` (for `surfnet_getConfidentialBalance`), and
    /// `aesKey` (for both).
    ///
    /// ## Example Request
    /// ```json
    /// {
    ///   "jsonrpc": "2.0",
    ///   "id": 1,
    ///   "method": "surfnet_deriveConfidentialKeys",
    ///   "params": [
    ///     "<base58, 64-byte signature over \"solana-conf-bal/v1\" || token account>"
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
    ///       "slot": 123456789,
    ///       "apiVersion": "2.3.8"
    ///     },
    ///     "value": {
    ///       "elgamalPubkey": "<base58, 32 bytes>",
    ///       "elgamalSecretKey": "<base58, 32 bytes>",
    ///       "aesKey": "<base58, 16 bytes>"
    ///     }
    ///   },
    ///   "id": 1
    /// }
    /// ```
    ///
    /// # Notes
    /// The owner's *signing* key never crosses the wire: the caller signs the canonical seed message
    /// locally and sends only the signature, so a hardware signer, which never exposes its signing
    /// key, can drive this. The signature is used only as key material and is not stored.
    ///
    /// What that does and does not buy is worth stating plainly. Because the ElGamal secret is a
    /// HKDF input, `signature` is exactly as sensitive as the derived confidential keys: anyone who
    /// sees it recomputes them offline.
    ///
    /// The derived `elgamalSecretKey` and `aesKey` do travel back in the response, and
    /// `surfnet_getConfidentialBalance` takes them back as inputs. That is the point of the
    /// cheatcode; it is what removes the client-side crypto dependency. It does mean the
    /// confidential keys are transported and are only as private as the RPC connection. This is a
    /// simnet testing convenience, not a key-management pattern to carry to a live cluster.
    #[rpc(meta, name = "surfnet_deriveConfidentialKeys")]
    fn derive_confidential_keys(
        &self,
        meta: Self::Metadata,
        signature: String,
    ) -> Result<RpcResponse<DeriveConfidentialKeysResponse>>;

    /// A "cheat code" method for developers to write program data at a specified offset in Surfpool.
    ///
    /// This method allows developers to write large Solana programs by sending data in chunks,
    /// bypassing transaction size limits by using RPC size limits (5MB) instead.
    ///
    /// ## Parameters
    /// - `program_id`: The public key of the program account, as a base-58 encoded string.
    /// - `data`: Hex-encoded program data chunk to write.
    /// - `offset`: The byte offset at which to write this data chunk.
    /// - `authority` (optional): The base-58 encoded public key of the authority allowed to write to the program. If omitted, defaults to the system program.
    ///
    /// ## Returns
    /// A `RpcResponse<()>` indicating whether the write was successful.
    ///
    /// ## Example Request
    /// ```json
    /// {
    ///   "jsonrpc": "2.0",
    ///   "id": 1,
    ///   "method": "surfnet_writeProgram",
    ///   "params": [
    ///     "program_pubkey",
    ///     "deadbeef...",
    ///     0
    ///   ]
    /// }
    /// ```
    ///
    /// ## Example Response
    /// ```json
    /// {
    ///   "jsonrpc": "2.0",
    ///   "result": {},
    ///   "id": 1
    /// }
    /// ```
    ///
    /// # Notes
    /// This method is designed to help developers deploy large programs by writing data incrementally.
    /// Multiple calls can be made with different offsets to build the complete program.
    /// The program account and program data account will be created automatically if they don't exist.
    #[rpc(meta, name = "surfnet_writeProgram")]
    fn write_program(
        &self,
        meta: Self::Metadata,
        program_id: String,
        data: String,
        offset: usize,
        authority: Option<String>,
    ) -> BoxFuture<Result<RpcResponse<()>>>;

    /// A cheat code to register a scenario with account overrides.
    ///
    /// ## Parameters
    /// - `scenario`: The Scenario object containing:
    ///   - `id`: Unique identifier for the scenario
    ///   - `name`: Human-readable name
    ///   - `description`: Description of the scenario
    ///   - `overrides`: Array of OverrideInstance objects, each containing:
    ///     - `id`: Unique identifier for this override instance
    ///     - `templateId`: Reference to the override template
    ///     - `values`: HashMap of field paths to override values
    ///     - `scenarioRelativeSlot`: The relative slot offset (from base slot) when this override should be applied
    ///     - `label`: Optional label for this override
    ///     - `enabled`: Whether this override is active
    ///     - `fetchBeforeUse`: If true, fetch fresh account data just before transaction execution (useful for price feeds, oracle updates, and dynamic balances)
    ///     - `account`: Account address (either `{ "pubkey": "..." }` or `{ "pda": { "programId": "...", "seeds": [...] } }`)
    ///   - `tags`: Array of tags for categorization
    ///   - `scripts` (optional): Array of scripts that let the scenario react to what transactions do. Each is Lua
    ///     source whose `on_slot(ctx)` function runs once per slot, after the slot's block is confirmed and before
    ///     the slot's overrides are applied; it reads accounts and queues overrides. Each contains:
    ///     - `id`: Unique identifier; a script with an id already in use replaces it
    ///     - `name`: Human-readable name
    ///     - `source`: Lua 5.4 source defining `on_slot(ctx)`
    ///     - `activeFrom` (optional): First relative slot the script is called at (default 1)
    ///     - `activeUntil` (optional): Relative slot the script stops at and is removed (default: never)
    ///     - `every` (optional): Call it every this many slots (default 1)
    ///     - `seed` (optional): Seed of the script's `ctx.random()`
    ///     - `instructionLimit` (optional): Most Lua VM instructions one call may run
    /// - `slot` (optional): The base slot from which relative slot offsets are calculated. If omitted, the next slot the surfnet produces. A base slot that is already produced is rejected with InvalidParams.
    ///
    /// ## Returns
    /// A `RpcResponse<()>` indicating whether the Scenario registration was successful.
    ///
    /// Overrides are applied when the surfnet produces their slot; nothing is applied during this call.
    /// `surfnet_timeTravel` produces only the next slot before it jumps, so overrides scheduled in the slots it skips are never applied; step one slot at a time.
    ///
    /// ## Example Request (with slot)
    /// ```json
    /// {
    ///   "jsonrpc": "2.0",
    ///   "id": 1,
    ///   "method": "surfnet_registerScenario",
    ///   "params": [
    ///     {
    ///       "id": "scenario-1",
    ///       "name": "Price Feed Override",
    ///       "description": "Override Pyth BTC/USD price at specific slots",
    ///       "overrides": [
    ///         {
    ///           "id": "override-1",
    ///           "templateId": "pyth_btcusd",
    ///           "values": {
    ///             "price_message.price_value": 67500,
    ///             "price_message.conf": 100,
    ///             "price_message.expo": -8
    ///           },
    ///           "scenarioRelativeSlot": 100,
    ///           "label": "Set BTC price to $67,500",
    ///           "enabled": true,
    ///           "fetchBeforeUse": false,
    ///           "account": {
    ///             "pubkey": "H6ARHf6YXhGYeQfUzQNGk6rDNnLBQKrenN712K4QJNYH"
    ///           }
    ///         }
    ///       ],
    ///       "tags": ["defi", "price-feed"]
    ///     },
    ///     355684458
    ///   ]
    /// }
    /// ```
    /// ## Example Request (without slot)
    /// ```json
    /// {
    ///   "jsonrpc": "2.0",
    ///   "id": 1,
    ///   "method": "surfnet_registerScenario",
    ///   "params": [
    ///     {
    ///       "id": "scenario-1",
    ///       "name": "Price Feed Override",
    ///       "description": "Override Pyth BTC/USD price",
    ///       "overrides": [
    ///         {
    ///           "id": "override-1",
    ///           "templateId": "pyth_btcusd",
    ///           "values": {
    ///             "price_message.price_value": 67500
    ///           },
    ///           "scenarioRelativeSlot": 100,
    ///           "label": "Set BTC price",
    ///           "enabled": true,
    ///           "fetchBeforeUse": true,
    ///           "account": {
    ///             "pubkey": "H6ARHf6YXhGYeQfUzQNGk6rDNnLBQKrenN712K4QJNYH"
    ///           }
    ///         }
    ///       ],
    ///       "tags": []
    ///     }
    ///   ]
    /// }
    /// ```
    ///
    /// ## Example Response
    /// ```json
    /// {
    ///   "jsonrpc": "2.0",
    ///   "context": {
    ///     "slot": 355684457,
    ///     "apiVersion": "2.2.2"
    ///   },
    ///   "value": null,
    ///   "id": 1
    /// }
    /// ```
    #[rpc(meta, name = "surfnet_registerScenario")]
    fn register_scenario(
        &self,
        meta: Self::Metadata,
        scenario: Scenario,
        slot: Option<Slot>,
    ) -> BoxFuture<Result<RpcResponse<()>>>;
}

#[allow(clippy::disallowed_methods)] // cheatcodes accept no minContextSlot; each picks its own slot
fn cheatcode_response<T>(slot: Slot, value: T) -> RpcResponse<T> {
    RpcResponse {
        context: RpcResponseContext::new(slot),
        value,
    }
}

#[derive(Clone)]
pub struct SurfnetCheatcodesRpc {
    pub registered_methods: Arc<RwLock<Vec<String>>>,
}
impl SurfnetCheatcodesRpc {
    pub fn empty() -> Self {
        Self {
            registered_methods: Arc::new(RwLock::new(vec![])),
        }
    }
    pub fn is_available_cheatcode(&self, cheatcode: &String) -> bool {
        let Ok(methods) = self.registered_methods.read() else {
            return false;
        };
        methods.contains(cheatcode)
    }
}

impl SurfnetCheatcodes for SurfnetCheatcodesRpc {
    type Metadata = Option<RunloopContext>;

    fn set_account(
        &self,
        meta: Self::Metadata,
        pubkey_str: String,
        update: AccountUpdate,
    ) -> BoxFuture<Result<RpcResponse<()>>> {
        let pubkey = match verify_pubkey(&pubkey_str) {
            Ok(res) => res,
            Err(e) => return e.into(),
        };
        // apply_account_update only reports insertion failures as events, so reject here.
        if let Err(e) = reject_managed_sysvar(&pubkey) {
            return e.into();
        }
        let account_update_opt = match update.to_account_ext() {
            Err(e) => return Box::pin(future::err(e)),
            Ok(res) => res,
        };

        let SurfnetRpcContext {
            svm_locker,
            remote_ctx,
        } = match meta.get_rpc_context(CommitmentConfig::confirmed()) {
            Ok(res) => res,
            Err(e) => return e.into(),
        };

        Box::pin(async move {
            let (account_to_set, latest_absolute_slot) = if let Some(account) = account_update_opt {
                (
                    GetAccountResult::FoundAccount(pubkey, account, AccountSource::Generated),
                    svm_locker.get_latest_absolute_slot(),
                )
            } else {
                // otherwise, we need to fetch the account and apply the update
                let SvmAccessContext {
                    slot, inner: mut account_result_to_update,
                    ..
                } = svm_locker.get_account(&remote_ctx, &pubkey, Some(Box::new(move |svm_locker| {

                            // if the account does not exist locally or in the remote, create a new account with default values
                            svm_locker.simnet_events_tx().info(format!(
                                "Account {pubkey} not found, creating a new account from default values"
                            ));
                            GetAccountResult::FoundAccount(
                                pubkey,
                                solana_account::Account {
                                    lamports: 0,
                                    owner: system_program::id(),
                                    executable: false,
                                    rent_epoch: 0,
                                    data: vec![],
                                },
                                AccountSource::Generated,
                            )
                }))).await?;

                update.apply_ext(&mut account_result_to_update)?;
                (account_result_to_update, slot)
            };

            svm_locker.apply_account_update(account_to_set, AccountUpdatePolicy::Authoritative)?;

            Ok(cheatcode_response(latest_absolute_slot, ()))
        })
    }

    fn disable_cheatcode(
        &self,
        meta: Self::Metadata,
        cheatcodes_filter: CheatcodeFilter,
        control_config: Option<CheatcodeControlConfig>,
    ) -> Result<RpcResponse<()>> {
        let svm_locker = match meta.get_svm_locker() {
            Ok(locker) => locker,
            Err(e) => return Err(e.into()),
        };

        let CheatcodeControlConfig { lockout } = control_config.unwrap_or_default();
        let lockout = lockout.unwrap_or_default();

        if let Some(runloop_ctx) = meta {
            let Ok(mut cheatcode_ctx) = runloop_ctx.cheatcode_config.lock() else {
                return Err(jsonrpc_core::Error::internal_error());
            };

            if lockout {
                cheatcode_ctx.lockout();
            }

            match cheatcodes_filter {
                CheatcodeFilter::All(all) => {
                    if all.ne("all") {
                        return Err(SurfpoolError::disable_cheatcode(
                            "Invalid option provided for disabling all cheatcodes. Try using 'all' or providing an array of specific cheatcodes".to_string(),
                        )
                        .into());
                    }

                    let Ok(available_cheatcodes) = self.registered_methods.read() else {
                        return Err(jsonrpc_core::Error::internal_error());
                    };
                    cheatcode_ctx.disable_all(lockout, (*available_cheatcodes).clone());
                }
                CheatcodeFilter::List(cheatcodes) => {
                    // Validate all cheatcodes before disabling any (atomic processing)
                    for cheatcode in &cheatcodes {
                        if !lockout
                            && (cheatcode.eq("surfnet_enableCheatcode")
                                || cheatcode.eq("surfnet_disableCheatcode"))
                        {
                            return Err(SurfpoolError::disable_cheatcode(
                                "Cannot disable surfnet_enableCheatcode or surfnet_disableCheatcode rpc method when lockout is not enabled".to_string(),
                            )
                            .into());
                        }
                        if !self.is_available_cheatcode(cheatcode) {
                            return Err(SurfpoolError::disable_cheatcode(
                                "Invalid cheatcode rpc method".to_string(),
                            )
                            .into());
                        }
                    }
                    // Apply all after validation passes. With lockout, the
                    // methods are locked: disabled for good, already-disabled
                    // ones included.
                    if lockout {
                        cheatcode_ctx.lock_methods(&cheatcodes);
                    } else {
                        for cheatcode in cheatcodes {
                            if let Err(e) = cheatcode_ctx.disable_cheatcode(&cheatcode) {
                                return Err(SurfpoolError::disable_cheatcode(e).into());
                            }
                        }
                    }
                }
            }
        }

        Ok(cheatcode_response(
            svm_locker.get_latest_absolute_slot(),
            (),
        ))
    }

    fn enable_cheatcode(
        &self,
        meta: Self::Metadata,
        cheatcodes_filter: CheatcodeFilter,
    ) -> Result<RpcResponse<()>> {
        let svm_locker = match meta.get_svm_locker() {
            Ok(locker) => locker,
            Err(e) => return Err(e.into()),
        };
        if let Some(runloop_ctx) = meta {
            let Ok(mut cheatcode_ctx) = runloop_ctx.cheatcode_config.lock() else {
                return Err(jsonrpc_core::Error::internal_error());
            };
            match cheatcodes_filter {
                CheatcodeFilter::All(all) => {
                    if all.ne("all") {
                        return Err(SurfpoolError::enable_cheatcode(
                            "Invalid option provided for enabling all cheatcodes. Try using 'all' or providing an array of specific cheatcodes".to_string(),
                        )
                        .into());
                    }

                    // Locked methods stay disabled.
                    if let Err(e) = cheatcode_ctx.enable_all() {
                        return Err(SurfpoolError::enable_cheatcode(e).into());
                    }
                }
                CheatcodeFilter::List(cheatcodes) => {
                    for ref cheatcode in cheatcodes {
                        debug!("enabling cheatcode: {cheatcode}");
                        if !self.is_available_cheatcode(cheatcode) {
                            return Err(SurfpoolError::enable_cheatcode(
                                "Invalid cheatcode rpc method".to_string(),
                            )
                            .into());
                        }

                        if let Err(e) = cheatcode_ctx.enable_cheatcode(cheatcode) {
                            return Err(SurfpoolError::enable_cheatcode(e).into());
                        }
                    }
                }
            }
        }

        Ok(cheatcode_response(
            svm_locker.get_latest_absolute_slot(),
            (),
        ))
    }

    fn set_token_account(
        &self,
        meta: Self::Metadata,
        owner_str: String,
        mint_str: String,
        update: TokenAccountUpdate,
        some_token_program_str: Option<String>,
    ) -> BoxFuture<Result<RpcResponse<()>>> {
        let owner = match verify_pubkey(&owner_str) {
            Ok(res) => res,
            Err(e) => return e.into(),
        };

        let mint = match verify_pubkey(&mint_str) {
            Ok(res) => res,
            Err(e) => return e.into(),
        };

        let is_native_mint = mint == spl_token_interface::native_mint::id()
            || mint == spl_token_2022_interface::native_mint::id();
        let token_amount = update.amount.unwrap_or(0);

        let token_program_id = match some_token_program_str {
            Some(token_program_str) => match verify_pubkey(&token_program_str) {
                Ok(res) => res,
                Err(e) => return e.into(),
            },
            None => spl_token_interface::id(),
        };

        let associated_token_account =
            get_associated_token_address_with_program_id(&owner, &mint, &token_program_id);

        let SurfnetRpcContext {
            svm_locker,
            remote_ctx,
        } = match meta.get_rpc_context(CommitmentConfig::confirmed()) {
            Ok(res) => res,
            Err(e) => return e.into(),
        };

        Box::pin(async move {
            let confidential = update.confidential.clone();

            if confidential.is_some() && token_program_id != spl_token_2022_interface::id() {
                return Err(Error::invalid_params(
                    "confidential transfer accounts require the Token-2022 program (set tokenProgram to the Token-2022 program id)".to_string(),
                ));
            }

            let get_mint_result = svm_locker
                .get_account(&remote_ctx, &mint, None)
                .await?
                .inner;
            // Mirror the real `ConfigureAccount`: when the mint charges a
            // transfer fee, a confidential account also needs the companion
            // confidential-transfer fee-amount extension.
            let mint_has_transfer_fee = confidential.is_some()
                && !get_mint_result.is_none()
                && mint_has_transfer_fee_config(get_mint_result.expected_data());
            let SvmAccessContext {
                slot,
                inner: mut token_account,
                ..
            } = svm_locker
                .get_account(&remote_ctx, &associated_token_account, None)
                .await?;

            if token_account.is_none() {
                let mut default = TokenAccount::new(&token_program_id, owner, mint, None);
                let mint_data = (!get_mint_result.is_none())
                    .then(|| get_mint_result.expected_data().as_slice());
                let mut data = default.pack_associated_account(mint_data).map_err(|e| {
                    Error::invalid_params(format!("Failed to initialize token account: {e}"))
                })?;
                let minimum_rent = svm_locker.with_svm_reader(|svm_reader| {
                    svm_reader
                        .inner
                        .minimum_balance_for_rent_exemption(data.len())
                });
                let lamports = if is_native_mint {
                    default = TokenAccount::new(&token_program_id, owner, mint, Some(minimum_rent));
                    data = default.pack_into_preserving_extensions(&data)?;
                    minimum_rent.checked_add(token_amount).ok_or_else(|| {
                        Error::invalid_params("Native token balance overflows lamports")
                    })?
                } else {
                    minimum_rent
                };
                token_account = GetAccountResult::FoundAccount(
                    associated_token_account,
                    Account {
                        lamports,
                        owner: token_program_id,
                        executable: false,
                        rent_epoch: 0,
                        data,
                    },
                    AccountSource::Generated,
                );
            }

            let mut token_account_data = TokenAccount::unpack(token_account.expected_data())
                .map_err(|e| {
                    Error::invalid_params(format!("Failed to unpack token account data: {}", e))
                })?;

            update.apply(&mut token_account_data)?;

            let (final_account_bytes, final_lamports) = if let Some(conf) = &confidential {
                // Confidential accounts carry the Token-2022 confidential-transfer
                // extension, so the base-only packing path can't represent them.
                let base = match &token_account_data {
                    TokenAccount::SplToken2022(base) => *base,
                    TokenAccount::SplToken(_) => {
                        return Err(Error::invalid_params(
                            "confidential transfer accounts require the Token-2022 program"
                                .to_string(),
                        ));
                    }
                };
                let data =
                    build_confidential_token_account_data(&base, mint_has_transfer_fee, conf)
                        .map_err(Error::invalid_params)?;
                let rent = svm_locker.with_svm_reader(|svm_reader| {
                    svm_reader
                        .inner
                        .minimum_balance_for_rent_exemption(data.len())
                });
                (data, Some(rent))
            } else {
                let data = token_account_data
                    .pack_into_preserving_extensions(token_account.expected_data())
                    .map_err(|e| {
                        Error::invalid_params(format!("Failed to pack token account data: {}", e))
                    })?;
                // Wrapped SOL backs the post-update amount with lamports on top
                // of the rent floor for the account's actual size, extensions
                // included.
                let lamports = is_native_mint
                    .then(|| {
                        svm_locker
                            .with_svm_reader(|svm_reader| {
                                svm_reader
                                    .inner
                                    .minimum_balance_for_rent_exemption(data.len())
                            })
                            .checked_add(token_account_data.amount())
                            .ok_or_else(|| {
                                Error::invalid_params("Native token balance overflows lamports")
                            })
                    })
                    .transpose()?;
                (data, lamports)
            };

            token_account.apply_update(|account| {
                // Native balances encode wrapped SOL in lamports, while confidential layouts may resize.
                if let Some(final_lamports) = final_lamports {
                    account.lamports = final_lamports;
                }
                account.data = final_account_bytes.clone();
                Ok(())
            })?;
            svm_locker.apply_account_update(token_account, AccountUpdatePolicy::Authoritative)?;

            Ok(cheatcode_response(slot, ()))
        })
    }

    fn set_mint(
        &self,
        meta: Self::Metadata,
        mint_str: String,
        update: MintUpdate,
        some_token_program_str: Option<String>,
    ) -> BoxFuture<Result<RpcResponse<()>>> {
        let mint = match verify_pubkey(&mint_str) {
            Ok(res) => res,
            Err(e) => return e.into(),
        };

        let requested_token_program = match some_token_program_str {
            Some(token_program_str) => match verify_pubkey(&token_program_str) {
                Ok(res) => Some(res),
                Err(e) => return e.into(),
            },
            None => None,
        };
        let new_mint_token_program =
            requested_token_program.unwrap_or_else(spl_token_interface::id);

        let SurfnetRpcContext {
            svm_locker,
            remote_ctx,
        } = match meta.get_rpc_context(CommitmentConfig::confirmed()) {
            Ok(res) => res,
            Err(e) => return e.into(),
        };

        Box::pin(async move {
            let confidential = update.confidential.clone();

            let SvmAccessContext {
                slot,
                inner: mut mint_account,
                ..
            } = svm_locker
                .get_account(
                    &remote_ctx,
                    &mint,
                    Some(Box::new(move |_| {
                        GetAccountResult::FoundAccount(
                            mint,
                            Account {
                                lamports: 0,
                                owner: new_mint_token_program,
                                executable: false,
                                rent_epoch: 0,
                                data: MintAccount::new(&new_mint_token_program).pack_into_vec(),
                            },
                            AccountSource::Generated,
                        )
                    })),
                )
                .await?;

            let token_program_id = mint_account.clone().map_account()?.owner;
            if token_program_id != spl_token_interface::id()
                && token_program_id != spl_token_2022_interface::id()
            {
                return Err(Error::invalid_params(format!(
                    "mint {mint} is owned by {token_program_id}, which is neither the SPL Token nor the Token-2022 program"
                )));
            }
            if let Some(requested) =
                requested_token_program.filter(|requested| *requested != token_program_id)
            {
                return Err(Error::invalid_params(format!(
                    "mint {mint} is owned by {token_program_id}, not the requested token program {requested}"
                )));
            }
            if confidential.is_some() && token_program_id != spl_token_2022_interface::id() {
                return Err(Error::invalid_params(
                    "confidential transfer mints require the Token-2022 program (set tokenProgram to the Token-2022 program id)".to_string(),
                ));
            }

            let mut mint_data = MintAccount::unpack(mint_account.expected_data())
                .map_err(|e| Error::invalid_params(format!("Failed to unpack mint data: {}", e)))?;

            update.apply(&mut mint_data)?;

            let final_mint_bytes = if let Some(conf) = &confidential {
                let base = match &mint_data {
                    MintAccount::SplToken2022(base) => *base,
                    MintAccount::SplToken(_) => {
                        return Err(Error::invalid_params(
                            "confidential transfer mints require the Token-2022 program"
                                .to_string(),
                        ));
                    }
                };
                build_confidential_mint_data(mint_account.expected_data(), &base, conf)
                    .map_err(Error::invalid_params)?
            } else {
                mint_data
                    .pack_into_preserving_extensions(mint_account.expected_data())
                    .map_err(|e| Error::invalid_params(format!("Failed to pack mint data: {e}")))?
            };

            let rent_floor = svm_locker.with_svm_reader(|svm_reader| {
                svm_reader
                    .inner
                    .minimum_balance_for_rent_exemption(final_mint_bytes.len())
            });

            mint_account.apply_update(|account| {
                account.lamports = account.lamports.max(rent_floor);
                account.data = final_mint_bytes.clone();
                Ok(())
            })?;
            svm_locker.apply_account_update(mint_account, AccountUpdatePolicy::Authoritative)?;

            Ok(cheatcode_response(slot, ()))
        })
    }

    /// Clones a program account from one program ID to another.
    /// A program account contains a pointer to a program data account, which is a PDA derived from the program ID.
    /// So, when cloning a program account, we need to clone the program data account as well.
    ///
    /// This method will:
    ///  1. Get the program account for the source program ID.
    ///  2. Get the program data account for the source program ID.
    ///  3. Calculate the program data address for the destination program ID.
    ///  4. Set the destination program account's data to point to the calculated destination program address.
    ///  5. Copy the source program data account to the destination program data account.
    fn clone_program_account(
        &self,
        meta: Self::Metadata,
        source_program_id: String,
        destination_program_id: String,
    ) -> BoxFuture<Result<RpcResponse<()>>> {
        let source_program_id = match verify_pubkey(&source_program_id) {
            Ok(res) => res,
            Err(e) => return e.into(),
        };
        let destination_program_id = match verify_pubkey(&destination_program_id) {
            Ok(res) => res,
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
            let SvmAccessContext { slot, .. } = svm_locker
                .clone_program_account(&remote_ctx, &source_program_id, &destination_program_id)
                .await?;

            Ok(cheatcode_response(slot, ()))
        })
    }

    fn profile_transaction(
        &self,
        meta: Self::Metadata,
        transaction_data_b64: String,
        tag: Option<String>,
        config: Option<RpcProfileResultConfig>,
    ) -> BoxFuture<Result<RpcResponse<UiKeyedProfileResult>>> {
        Box::pin(async move {
            let transaction = into_versioned_transaction(decode_transaction(
                transaction_data_b64,
                solana_transaction_status::TransactionBinaryEncoding::Base64,
            )?);

            let SurfnetRpcContext {
                svm_locker,
                remote_ctx,
            } = meta.get_rpc_context(CommitmentConfig::confirmed())?;

            let SvmAccessContext {
                slot, inner: uuid, ..
            } = svm_locker
                .profile_transaction(&remote_ctx, transaction, tag.clone())
                .await?;

            let key = UuidOrSignature::Uuid(uuid);

            let config = config.unwrap_or_default();
            let ui_result = svm_locker
                .get_profile_result(key, &config)?
                .ok_or(SurfpoolError::expected_profile_not_found(&key))?;

            Ok(cheatcode_response(slot, ui_result))
        })
    }

    fn get_profile_results_by_tag(
        &self,
        meta: Self::Metadata,
        tag: String,
        config: Option<RpcProfileResultConfig>,
    ) -> Result<RpcResponse<Option<Vec<UiKeyedProfileResult>>>> {
        let config = config.unwrap_or_default();
        let svm_locker = meta.get_svm_locker()?;
        let profiles = svm_locker.get_profile_results_by_tag(tag, &config)?;
        let slot = svm_locker.get_latest_absolute_slot();
        Ok(cheatcode_response(slot, profiles))
    }

    fn set_supply(
        &self,
        meta: Self::Metadata,
        update: SupplyUpdate,
    ) -> BoxFuture<Result<RpcResponse<()>>> {
        let svm_locker = match meta.get_svm_locker() {
            Ok(locker) => locker,
            Err(e) => return e.into(),
        };

        // validate non-circulating accounts are valid pubkeys
        if let Some(ref non_circulating_accounts) = update.non_circulating_accounts {
            if let Err(e) = verify_pubkeys(non_circulating_accounts) {
                return e.into();
            }
        }

        Box::pin(async move {
            let latest_absolute_slot = svm_locker.with_svm_writer(|svm_writer| {
                // update the supply fields if provided
                if let Some(total) = update.total {
                    svm_writer.total_supply = total;
                }

                if let Some(circulating) = update.circulating {
                    svm_writer.circulating_supply = circulating;
                }

                if let Some(non_circulating) = update.non_circulating {
                    svm_writer.non_circulating_supply = non_circulating;
                }

                if let Some(ref accounts) = update.non_circulating_accounts {
                    svm_writer.non_circulating_accounts = accounts.clone();
                }

                svm_writer.get_latest_absolute_slot()
            });

            Ok(cheatcode_response(latest_absolute_slot, ()))
        })
    }

    fn set_program_authority(
        &self,
        meta: Self::Metadata,
        program_id_str: String,
        new_authority_str: Option<String>,
    ) -> BoxFuture<Result<RpcResponse<()>>> {
        let program_id = match verify_pubkey(&program_id_str) {
            Ok(res) => res,
            Err(e) => return e.into(),
        };
        let new_authority = if let Some(ref new_authority_str) = new_authority_str {
            match verify_pubkey(new_authority_str) {
                Ok(res) => Some(res),
                Err(e) => return e.into(),
            }
        } else {
            None
        };

        let SurfnetRpcContext {
            svm_locker,
            remote_ctx,
        } = match meta.get_rpc_context(CommitmentConfig::confirmed()) {
            Ok(res) => res,
            Err(e) => return e.into(),
        };
        Box::pin(async move {
            let SvmAccessContext { slot, .. } = svm_locker
                .set_program_authority(&remote_ctx, program_id, new_authority)
                .await?;

            Ok(cheatcode_response(slot, ()))
        })
    }

    fn get_transaction_profile(
        &self,
        meta: Self::Metadata,
        signature_or_uuid: UuidOrSignature,
        config: Option<RpcProfileResultConfig>,
    ) -> Result<RpcResponse<Option<UiKeyedProfileResult>>> {
        let config = config.unwrap_or_default();
        let svm_locker = meta.get_svm_locker()?;
        let profile_result = svm_locker.get_profile_result(signature_or_uuid, &config)?;
        let context_slot = profile_result
            .as_ref()
            .map(|pr| pr.slot)
            .unwrap_or_else(|| svm_locker.get_latest_absolute_slot());
        Ok(cheatcode_response(context_slot, profile_result))
    }

    fn register_idl(
        &self,
        meta: Self::Metadata,
        idl: Idl,
        slot: Option<Slot>,
    ) -> Result<RpcResponse<()>> {
        let svm_locker = match meta.get_svm_locker() {
            Ok(locker) => locker,
            Err(e) => return Err(e.into()),
        };
        svm_locker.register_idl(idl, slot)?;
        Ok(cheatcode_response(
            svm_locker.get_latest_absolute_slot(),
            (),
        ))
    }

    fn get_idl(
        &self,
        meta: Self::Metadata,
        program_id: String,
        slot: Option<Slot>,
    ) -> Result<RpcResponse<Option<Idl>>> {
        let svm_locker = match meta.get_svm_locker() {
            Ok(locker) => locker,
            Err(e) => return Err(e.into()),
        };
        let program_id = match verify_pubkey(&program_id) {
            Ok(pk) => pk,
            Err(e) => return Err(e.into()),
        };
        let idl = svm_locker.get_idl(&program_id, slot);
        let slot = slot.unwrap_or_else(|| svm_locker.get_latest_absolute_slot());
        Ok(cheatcode_response(slot, idl))
    }

    fn get_local_signatures(
        &self,
        meta: Self::Metadata,
        limit: Option<u64>,
    ) -> BoxFuture<Result<RpcResponse<Vec<RpcLogsResponse>>>> {
        let svm_locker = match meta.get_svm_locker() {
            Ok(locker) => locker,
            Err(e) => return e.into(),
        };

        let limit = limit.unwrap_or(50);
        let latest = svm_locker.get_latest_absolute_slot();
        if limit == 0 {
            return Box::pin(async move { Ok(cheatcode_response(latest, Vec::new())) });
        }

        let mut items: Vec<(
            String,
            Slot,
            Option<solana_transaction_error::TransactionError>,
            Vec<String>,
        )> = svm_locker.with_svm_reader(|svm_reader| {
            svm_reader
                .transactions
                .into_iter()
                .map(|iter| {
                    iter.map(|(sig, status)| {
                        let (transaction_with_status_meta, _) = status.expect_processed();
                        (
                            sig,
                            transaction_with_status_meta.slot,
                            transaction_with_status_meta.meta.status.clone().err(),
                            transaction_with_status_meta
                                .meta
                                .log_messages
                                .clone()
                                .unwrap_or_default(),
                        )
                    })
                    .collect()
                })
                .unwrap_or_default()
        });

        items.sort_by(|a, b| b.1.cmp(&a.1));
        items.truncate(limit as usize);

        let value: Vec<RpcLogsResponse> = items
            .into_iter()
            .map(|(signature, _slot, err, logs)| RpcLogsResponse {
                signature,
                err: err.map(|e| e.into()),
                logs,
            })
            .collect();

        Box::pin(async move { Ok(cheatcode_response(latest, value)) })
    }

    fn pause_clock(&self, meta: Self::Metadata) -> Result<EpochInfo> {
        let key = meta.as_ref().map(|ctx| ctx.id.clone()).unwrap_or_default();
        let surfnet_command_tx: crossbeam_channel::Sender<SimnetCommand> =
            meta.get_surfnet_command_tx()?;

        // Create a channel to receive confirmation
        let (response_tx, response_rx) = crossbeam_channel::bounded(1);

        // Send pause command with confirmation
        let _ = surfnet_command_tx.send(SimnetCommand::CommandClock(
            key,
            ClockCommand::PauseWithConfirmation(response_tx),
        ));

        // Wait for confirmation with timeout
        response_rx
            .recv_timeout(std::time::Duration::from_secs(2))
            .map_err(|e| jsonrpc_core::Error {
                code: jsonrpc_core::ErrorCode::InternalError,
                message: format!("Failed to confirm clock pause: {}", e),
                data: None,
            })
    }

    fn resume_clock(&self, meta: Self::Metadata) -> Result<EpochInfo> {
        let key = meta.as_ref().map(|ctx| ctx.id.clone()).unwrap_or_default();
        let surfnet_command_tx: crossbeam_channel::Sender<SimnetCommand> =
            meta.get_surfnet_command_tx()?;
        let _ = surfnet_command_tx.send(SimnetCommand::CommandClock(key, ClockCommand::Resume));
        meta.with_svm_reader(|svm_reader| svm_reader.latest_epoch_info.clone())
            .map_err(Into::into)
    }

    fn time_travel(
        &self,
        meta: Self::Metadata,
        config: Option<TimeTravelConfig>,
    ) -> Result<EpochInfo> {
        let key = meta.as_ref().map(|ctx| ctx.id.clone()).unwrap_or_default();
        let time_travel_config = config.unwrap_or_default();
        let simnet_command_tx = meta.get_surfnet_command_tx()?;
        let svm_locker = meta.get_svm_locker()?;

        let epoch_info = svm_locker.time_travel(key, simnet_command_tx, time_travel_config)?;

        Ok(epoch_info)
    }

    fn reset_account(
        &self,
        meta: Self::Metadata,
        pubkey: String,
        config: Option<ResetAccountConfig>,
    ) -> Result<RpcResponse<()>> {
        let svm_locker = meta.get_svm_locker()?;
        let pubkey = verify_pubkey(&pubkey)?;
        let config = config.unwrap_or_default();
        let include_owned_accounts = config.include_owned_accounts.unwrap_or_default();
        svm_locker.reset_account(pubkey, include_owned_accounts)?;
        Ok(cheatcode_response(
            svm_locker.get_latest_absolute_slot(),
            (),
        ))
    }

    fn reset_network(&self, meta: Self::Metadata) -> BoxFuture<Result<RpcResponse<()>>> {
        let SurfnetRpcContext {
            svm_locker,
            remote_ctx,
        } = match meta.get_rpc_context(CommitmentConfig::confirmed()) {
            Ok(res) => res,
            Err(e) => return e.into(),
        };

        // Extract just the remote client from the tuple (ignore commitment config)
        let remote_client = remote_ctx.as_ref().map(|(client, _)| client.clone());

        Box::pin(async move {
            svm_locker.reset_network(&remote_client).await?;
            Ok(cheatcode_response(
                svm_locker.get_latest_absolute_slot(),
                (),
            ))
        })
    }

    fn offline_account(
        &self,
        meta: Self::Metadata,
        pubkey_str: String,
        config: Option<OfflineAccountConfig>,
    ) -> BoxFuture<Result<RpcResponse<()>>> {
        let SurfnetRpcContext { svm_locker, .. } =
            match meta.get_rpc_context(CommitmentConfig::confirmed()) {
                Ok(res) => res,
                Err(e) => return e.into(),
            };
        let pubkey = match verify_pubkey(&pubkey_str) {
            Ok(res) => res,
            Err(e) => return e.into(),
        };
        let config = config.unwrap_or_default();
        let include_owned_accounts = config.include_owned_accounts.unwrap_or_default();

        Box::pin(async move {
            svm_locker
                .insert_offline_account(pubkey, include_owned_accounts)
                .await?;
            Ok(cheatcode_response(
                svm_locker.get_latest_absolute_slot(),
                (),
            ))
        })
    }

    fn stream_account(
        &self,
        meta: Self::Metadata,
        pubkey_str: String,
        config: Option<StreamAccountConfig>,
    ) -> Result<RpcResponse<()>> {
        let svm_locker = meta.get_svm_locker()?;
        let pubkey = verify_pubkey(&pubkey_str)?;
        let config = config.unwrap_or_default();
        let include_owned_accounts = config.include_owned_accounts.unwrap_or_default();
        svm_locker.stream_account(pubkey, include_owned_accounts)?;
        Ok(cheatcode_response(
            svm_locker.get_latest_absolute_slot(),
            (),
        ))
    }

    fn stream_accounts(
        &self,
        meta: Self::Metadata,
        accounts: Vec<StreamAccountsEntry>,
    ) -> Result<RpcResponse<()>> {
        let svm_locker = meta.get_svm_locker()?;
        for entry in accounts {
            let pubkey = verify_pubkey(&entry.pubkey)?;
            let include_owned_accounts = entry.include_owned_accounts.unwrap_or_default();
            svm_locker.stream_account(pubkey, include_owned_accounts)?;
        }
        Ok(cheatcode_response(
            svm_locker.get_latest_absolute_slot(),
            (),
        ))
    }

    fn get_streamed_accounts(
        &self,
        meta: Self::Metadata,
    ) -> Result<RpcResponse<GetStreamedAccountsResponse>> {
        let svm_locker = meta.get_svm_locker()?;

        let value = svm_locker.with_svm_reader(|svm_reader| {
            let accounts: Vec<_> = svm_reader
                .streamed_accounts
                .into_iter()
                .map(|iter| iter.collect())
                .unwrap_or_default();
            GetStreamedAccountsResponse::from_iter(accounts)
        });

        Ok(cheatcode_response(
            svm_locker.get_latest_absolute_slot(),
            value,
        ))
    }

    fn get_surfnet_info(
        &self,
        meta: Self::Metadata,
    ) -> Result<RpcResponse<GetSurfnetInfoResponse>> {
        let svm_locker = meta.get_svm_locker()?;
        let runbook_executions = svm_locker.runbook_executions();
        // Status and start time under one guard: the compat entry projected
        // from them must be self-consistent within a response.
        let (startup_status, started_at) = svm_locker.with_svm_reader(|svm_reader| {
            let started_at = svm_reader
                .start_time
                .duration_since(std::time::UNIX_EPOCH)
                .map(|elapsed| elapsed.as_secs() as u32)
                .unwrap_or_default();
            (svm_reader.startup_status().clone(), started_at)
        });
        let value =
            GetSurfnetInfoResponse::with_startup(runbook_executions, startup_status, started_at);

        Ok(cheatcode_response(
            svm_locker.get_latest_absolute_slot(),
            value,
        ))
    }

    fn get_confidential_balance(
        &self,
        meta: Self::Metadata,
        token_account_str: String,
        keys: ConfidentialBalanceKeys,
    ) -> BoxFuture<Result<RpcResponse<GetConfidentialBalanceResponse>>> {
        let token_account = match verify_pubkey(&token_account_str) {
            Ok(res) => res,
            Err(e) => return e.into(),
        };

        if keys.aes_key.is_none() && keys.elgamal_secret_key.is_none() {
            return Box::pin(future::err(Error::invalid_params(
                "at least one of aesKey (available balance) or elgamalSecretKey (pending balance) is required".to_string(),
            )));
        }

        let SurfnetRpcContext {
            svm_locker,
            remote_ctx,
        } = match meta.get_rpc_context(CommitmentConfig::confirmed()) {
            Ok(res) => res,
            Err(e) => return e.into(),
        };

        Box::pin(async move {
            let SvmAccessContext {
                slot,
                inner: account_result,
                ..
            } = svm_locker
                .get_account(&remote_ctx, &token_account, None)
                .await?;

            let account = account_result.map_account()?;
            if account.owner != spl_token_2022_interface::id() {
                return Err(Error::invalid_params(format!(
                    "{token_account} is not owned by the Token-2022 program (owner: {})",
                    account.owner
                )));
            }

            let balance = decrypt_confidential_balances(&account.data, &keys)
                .map_err(Error::invalid_params)?;

            Ok(cheatcode_response(slot, balance))
        })
    }

    fn derive_confidential_keys(
        &self,
        meta: Self::Metadata,
        signature: String,
    ) -> Result<RpcResponse<DeriveConfidentialKeysResponse>> {
        let svm_locker = meta.get_svm_locker()?;
        let keys = derive_confidential_keys(&signature).map_err(Error::invalid_params)?;
        Ok(cheatcode_response(
            svm_locker.get_latest_absolute_slot(),
            keys,
        ))
    }

    fn write_program(
        &self,
        meta: Self::Metadata,
        program_id_str: String,
        data_hex: String,
        offset: usize,
        authority: Option<String>,
    ) -> BoxFuture<Result<RpcResponse<()>>> {
        // Validate program_id
        let program_id = match verify_pubkey(&program_id_str) {
            Ok(res) => res,
            Err(e) => return e.into(),
        };

        let authority = if let Some(ref authority_str) = authority {
            match verify_pubkey(authority_str) {
                Ok(res) => Some(res),
                Err(e) => return e.into(),
            }
        } else {
            None
        };

        // Decode hex data
        let data = match hex::decode(&data_hex) {
            Ok(data) => data,
            Err(e) => {
                return Box::pin(future::err(Error::invalid_params(format!(
                    "Invalid hex data provided: {}",
                    e
                ))));
            }
        };

        // Validate offset doesn't cause overflow
        if offset.checked_add(data.len()).is_none() {
            return Box::pin(future::err(Error::invalid_params(
                "Offset + data length causes integer overflow",
            )));
        }

        let SurfnetRpcContext {
            svm_locker,
            remote_ctx,
        } = match meta.get_rpc_context(CommitmentConfig::confirmed()) {
            Ok(res) => res,
            Err(e) => return e.into(),
        };

        Box::pin(async move {
            let slot = svm_locker.get_latest_absolute_slot();

            svm_locker
                .write_program(program_id, authority, offset, &data, &remote_ctx)
                .await?;

            Ok(cheatcode_response(slot, ()))
        })
    }

    fn export_snapshot(
        &self,
        meta: Self::Metadata,
        config: Option<ExportSnapshotConfig>,
    ) -> Result<RpcResponse<BTreeMap<String, AccountSnapshot>>> {
        let config = config.unwrap_or_default();
        let svm_locker = meta.get_svm_locker()?;
        let snapshot = svm_locker.export_snapshot(config)?;
        Ok(cheatcode_response(
            svm_locker.get_latest_absolute_slot(),
            snapshot,
        ))
    }

    fn register_scenario(
        &self,
        meta: Self::Metadata,
        scenario: Scenario,
        slot: Option<Slot>,
    ) -> BoxFuture<Result<RpcResponse<()>>> {
        let SurfnetRpcContext { svm_locker, .. } =
            match meta.get_rpc_context(CommitmentConfig::confirmed()) {
                Ok(res) => res,
                Err(e) => return e.into(),
            };

        Box::pin(async move {
            svm_locker.register_scenario(scenario, slot)?;

            Ok(cheatcode_response(
                svm_locker.get_latest_absolute_slot(),
                (),
            ))
        })
    }
}

#[cfg(test)]
mod tests {
    use base64::Engine as _;
    use solana_account_decoder::{
        UiAccountData, UiAccountEncoding, parse_account_data::ParsedAccount,
    };
    use solana_keypair::Keypair;
    use solana_loader_v3_interface::state::UpgradeableLoaderState;
    use solana_program_pack::Pack;
    use solana_pubkey::Pubkey;
    use solana_signer::Signer;
    use solana_system_interface::instruction::create_account;
    use solana_transaction::{Transaction, versioned::VersionedTransaction};
    use spl_associated_token_account_interface::{
        address::get_associated_token_address_with_program_id,
        instruction::create_associated_token_account,
    };
    use spl_token_2022_interface::instruction::{initialize_mint2, mint_to, transfer_checked};
    use spl_token_interface::state::Mint;
    use surfpool_types::{
        ExportSnapshotFilter, ExportSnapshotScope, RpcProfileDepth, UiAccountChange,
        UiAccountProfileState,
    };

    use super::*;
    use crate::{
        rpc::surfnet_cheatcodes::SurfnetCheatcodesRpc,
        tests::helpers::{
            TestSetup, UNHEALTHY_OFFSET, UNSANITARY_TRANSACTION_ERROR, scheduled_override_fixture,
            unsanitary_transactions,
        },
        types::confidential_key_signature,
    };

    /// Guards the canonical cheatcode method manifest in `surfpool-types`
    /// against drift: adding, removing, or renaming a method on the
    /// `SurfnetCheatcodes` trait without updating
    /// `SURFNET_CHEATCODE_METHODS` (and regenerating the TypeScript bindings
    /// via `npm run generate:kit-types` in `crates/sdk-node`) fails here.
    #[test]
    fn cheatcode_method_manifest_matches_registered_methods() {
        let mut io: jsonrpc_core::MetaIoHandler<Option<RunloopContext>> =
            jsonrpc_core::MetaIoHandler::default();
        io.extend_with(SurfnetCheatcodesRpc::empty().to_delegate());

        let mut registered: Vec<&str> = io.iter().map(|(name, _)| name.as_str()).collect();
        registered.sort_unstable();
        let mut manifest = surfpool_types::SURFNET_CHEATCODE_METHODS;
        manifest.sort_unstable();
        assert_eq!(registered, manifest);
    }

    /// Pins the wire shape of `TimeTravelConfig`, which is hand-mirrored in
    /// the TypeScript bindings
    /// (`crates/sdk-node/surfpool-sdk/kit/types/api.ts`). Update that mirror
    /// when this serialization changes.
    #[test]
    fn time_travel_config_wire_keys_are_stable() {
        for (config, expected) in [
            (
                TimeTravelConfig::AbsoluteEpoch(5),
                serde_json::json!({ "absoluteEpoch": 5 }),
            ),
            (
                TimeTravelConfig::AbsoluteSlot(6),
                serde_json::json!({ "absoluteSlot": 6 }),
            ),
            (
                TimeTravelConfig::AbsoluteSlotAt {
                    slot: 8,
                    timestamp: 9,
                },
                serde_json::json!({ "absoluteSlotAt": { "slot": 8, "timestamp": 9 } }),
            ),
            (
                TimeTravelConfig::AbsoluteTimestamp(7),
                serde_json::json!({ "absoluteTimestamp": 7 }),
            ),
        ] {
            assert_eq!(serde_json::to_value(&config).unwrap(), expected);
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_readiness_answer_flips_when_the_plan_seals() {
        let setup = TestSetup::new(SurfnetCheatcodesRpc::empty());

        let before = setup
            .rpc
            .get_surfnet_info(Some(setup.context.clone()))
            .expect("the surfnet should answer")
            .value;
        assert_eq!(
            before.runbook_executions.len(),
            1,
            "an unsealed plan answers with exactly the synthetic entry"
        );
        let entry = &before.runbook_executions[0];
        assert_eq!(
            entry.runbook_id,
            GetSurfnetInfoResponse::STARTUP_COMPAT_RUNBOOK_ID,
            "the outstanding work a poller sees is the startup entry"
        );
        assert!(
            entry.completed_at.is_none(),
            "an unsealed plan must read as outstanding work"
        );

        setup
            .context
            .svm_locker
            .seal_startup_plan(vec![])
            .expect("sealing an unsealed plan should be accepted");

        let after = setup
            .rpc
            .get_surfnet_info(Some(setup.context.clone()))
            .expect("the surfnet should answer")
            .value;
        assert!(
            after.runbook_executions.is_empty(),
            "sealing an empty plan is immediate readiness, which withdraws the \
             synthetic entry: {:?}",
            after.runbook_executions
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_get_transaction_profile() {
        // Create connection to local validator
        let client = TestSetup::new(SurfnetCheatcodesRpc::empty());
        let recent_blockhash = client
            .context
            .svm_locker
            .with_svm_reader(|svm_reader| svm_reader.latest_blockhash());

        // Generate a new keypair for the fee payer
        let payer = Keypair::new();

        let owner = Keypair::new();

        // Generate a second keypair for the token recipient
        let recipient = Keypair::new();

        // Airdrop 1 SOL to fee payer
        client
            .context
            .svm_locker
            .airdrop(&payer.pubkey(), 1_000_000_000)
            .unwrap()
            .unwrap();

        // Airdrop 1 SOL to recipient for rent exemption
        client
            .context
            .svm_locker
            .airdrop(&recipient.pubkey(), 1_000_000_000)
            .unwrap()
            .unwrap();

        // Generate keypair to use as address of mint
        let mint = Keypair::new();

        // Get default mint account size (in bytes), no extensions enabled
        let mint_space = Mint::LEN;
        let mint_rent = client.context.svm_locker.with_svm_reader(|svm_reader| {
            svm_reader
                .inner
                .minimum_balance_for_rent_exemption(mint_space)
        });

        // The associated token program creates Token-2022 accounts with the
        // ImmutableOwner extension, so each ATA below is larger than a plain token account.
        let ata_space =
            spl_token_2022_interface::extension::ExtensionType::try_calculate_account_len::<
                spl_token_2022_interface::state::Account,
            >(&[spl_token_2022_interface::extension::ExtensionType::ImmutableOwner])
            .unwrap();
        let ata_rent = client.context.svm_locker.with_svm_reader(|svm_reader| {
            svm_reader
                .inner
                .minimum_balance_for_rent_exemption(ata_space)
        });

        // Instruction to create new account for mint (token 2022 program)
        let create_account_instruction = create_account(
            &payer.pubkey(),                 // payer
            &mint.pubkey(),                  // new account (mint)
            mint_rent,                       // lamports
            mint_space as u64,               // space
            &spl_token_2022_interface::id(), // program id
        );

        // Instruction to initialize mint account data
        let initialize_mint_instruction = initialize_mint2(
            &spl_token_2022_interface::id(),
            &mint.pubkey(),        // mint
            &payer.pubkey(),       // mint authority
            Some(&payer.pubkey()), // freeze authority
            2,                     // decimals
        )
        .unwrap();

        // Calculate the associated token account address for fee_payer
        let source_ata = get_associated_token_address_with_program_id(
            &owner.pubkey(),                 // owner
            &mint.pubkey(),                  // mint
            &spl_token_2022_interface::id(), // program_id
        );

        // Instruction to create associated token account for fee_payer
        let create_source_ata_instruction = create_associated_token_account(
            &payer.pubkey(),                 // funding address
            &owner.pubkey(),                 // wallet address
            &mint.pubkey(),                  // mint address
            &spl_token_2022_interface::id(), // program id
        );

        // Calculate the associated token account address for recipient
        let destination_ata = get_associated_token_address_with_program_id(
            &recipient.pubkey(),             // owner
            &mint.pubkey(),                  // mint
            &spl_token_2022_interface::id(), // program_id
        );

        // Instruction to create associated token account for recipient
        let create_destination_ata_instruction = create_associated_token_account(
            &payer.pubkey(),                 // funding address
            &recipient.pubkey(),             // wallet address
            &mint.pubkey(),                  // mint address
            &spl_token_2022_interface::id(), // program id
        );

        // Amount of tokens to mint (100 tokens with 2 decimal places)
        let amount = 10_000;

        // Create mint_to instruction to mint tokens to the source token account
        let mint_to_instruction = mint_to(
            &spl_token_2022_interface::id(),
            &mint.pubkey(),     // mint
            &source_ata,        // destination
            &payer.pubkey(),    // authority
            &[&payer.pubkey()], // signer
            amount,             // amount
        )
        .unwrap();

        // Create transaction and add instructions
        let transaction = Transaction::new_signed_with_payer(
            &[
                create_account_instruction,
                initialize_mint_instruction,
                create_source_ata_instruction,
                create_destination_ata_instruction,
                mint_to_instruction,
            ],
            Some(&payer.pubkey()),
            &[&payer, &mint],
            recent_blockhash,
        );

        let signature = transaction.signatures[0];

        let (status_tx, _status_rx) = crossbeam_channel::unbounded();
        client
            .context
            .svm_locker
            .process_transaction(&None, transaction.into(), status_tx.clone(), false, true)
            .await
            .unwrap();

        // get profile and verify data
        {
            let ui_profile_result = client
                .rpc
                .get_transaction_profile(
                    Some(client.context.clone()),
                    UuidOrSignature::Signature(signature),
                    Some(RpcProfileResultConfig {
                        depth: Some(RpcProfileDepth::Instruction),
                        ..Default::default()
                    }),
                )
                .unwrap()
                .value
                .expect("missing profile result for processed transaction");

            // instruction 1: create_account
            {
                let ix_profile = ui_profile_result
                    .instruction_profiles
                    .as_ref()
                    .unwrap()
                    .first()
                    .expect("instruction profile should exist");
                assert!(
                    ix_profile.error_message.is_none(),
                    "Profile should succeed, found error: {}",
                    ix_profile.error_message.as_ref().unwrap()
                );
                assert_eq!(ix_profile.compute_units_consumed, 150);
                assert!(ix_profile.error_message.is_none());
                let account_states = &ix_profile.account_states;

                let UiAccountProfileState::Writable(sender_account_change) = account_states
                    .get(&payer.pubkey())
                    .expect("Payer account state should be present")
                else {
                    panic!("Expected account state to be Writable");
                };

                match sender_account_change {
                    UiAccountChange::Update(before, after) => {
                        assert_eq!(
                            after.lamports,
                            before.lamports - mint_rent - (2 * 5000), // two signers, so 2 * 5000 for fees
                            "Payer account should be original balance minus rent"
                        );
                    }
                    other => {
                        panic!("Expected account state to be an Update, got: {:?}", other);
                    }
                }

                let UiAccountProfileState::Writable(mint_account_change) = account_states
                    .get(&mint.pubkey())
                    .expect("Mint account state should be present")
                else {
                    panic!("Expected mint account state to be Writable");
                };
                match mint_account_change {
                    UiAccountChange::Create(mint_account) => {
                        assert_eq!(
                            mint_account.lamports, mint_rent,
                            "Mint account should have the correct rent amount"
                        );
                        assert_eq!(
                            mint_account.owner,
                            spl_token_2022_interface::id().to_string(),
                            "Mint account should be owned by the SPL Token program"
                        );
                        // initialized account data should be empty bytes
                        assert_eq!(
                        mint_account.data,
                        UiAccountData::Binary(
                            "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA==".into(),
                            UiAccountEncoding::Base64
                        ),
                    );
                    }
                    other => {
                        panic!("Expected account state to be an Update, got: {:?}", other);
                    }
                }
            }

            // instruction 2: initialize mint
            {
                let ix_profile = ui_profile_result
                    .instruction_profiles
                    .as_ref()
                    .unwrap()
                    .get(1)
                    .expect("instruction profile should exist");

                assert!(
                    ix_profile.error_message.is_none(),
                    "Profile should succeed, found error: {}",
                    ix_profile.error_message.as_ref().unwrap()
                );
                assert_eq!(ix_profile.compute_units_consumed, 1278);
                let account_states = &ix_profile.account_states;

                assert!(account_states.get(&payer.pubkey()).is_none());

                let UiAccountProfileState::Writable(mint_account_change) = account_states
                    .get(&mint.pubkey())
                    .expect("Mint account state should be present")
                else {
                    panic!("Expected mint account state to be Writable");
                };
                match mint_account_change {
                    UiAccountChange::Update(_before, after) => {
                        assert_eq!(
                            after.lamports, mint_rent,
                            "Mint account should have the correct rent amount"
                        );
                        assert_eq!(
                            after.owner,
                            spl_token_2022_interface::id().to_string(),
                            "Mint account should be owned by the SPL Token program"
                        );
                        // initialized account data should be empty bytes
                        assert_eq!(
                            after.data,
                            UiAccountData::Json(ParsedAccount {
                                program: "spl-token-2022".to_string(),
                                parsed: json!({
                                    "info": {
                                        "decimals": 2,
                                        "freezeAuthority": payer.pubkey().to_string(),
                                        "mintAuthority": payer.pubkey().to_string(),
                                        "isInitialized": true,
                                        "supply": "0",
                                    },
                                    "type": "mint"
                                }),
                                space: 82,
                            }),
                        );
                    }
                    other => {
                        panic!("Expected account state to be an Update, got: {:?}", other);
                    }
                }
            }

            // instruction 3: create token account
            {
                let ix_profile = ui_profile_result
                    .instruction_profiles
                    .as_ref()
                    .unwrap()
                    .get(2)
                    .expect("instruction profile should exist");
                assert!(
                    ix_profile.error_message.is_none(),
                    "Profile should succeed, found error: {}",
                    ix_profile.error_message.as_ref().unwrap()
                );

                let account_states = &ix_profile.account_states;

                let UiAccountProfileState::Writable(sender_account_change) = account_states
                    .get(&payer.pubkey())
                    .expect("Payer account state should be present")
                else {
                    panic!("Expected account state to be Writable");
                };

                match sender_account_change {
                    UiAccountChange::Update(before, after) => {
                        assert_eq!(
                            after.lamports,
                            before.lamports - ata_rent,
                            "Payer account should be original balance minus rent"
                        );
                    }
                    other => {
                        panic!("Expected account state to be an Update, got: {:?}", other);
                    }
                }

                let UiAccountProfileState::Writable(mint_account_change) = account_states
                    .get(&mint.pubkey())
                    .expect("Mint account state should be present")
                else {
                    panic!("Expected mint account state to be Writable");
                };
                match mint_account_change {
                    UiAccountChange::Unchanged(mint_account) => {
                        assert!(mint_account.is_some())
                    }
                    other => {
                        panic!("Expected account state to be Unchanged, got: {:?}", other);
                    }
                }

                let UiAccountProfileState::Writable(source_ata_change) = account_states
                    .get(&source_ata)
                    .expect("account state should be present")
                else {
                    panic!("Expected account state to be Writable");
                };

                match source_ata_change {
                    UiAccountChange::Create(new) => {
                        assert_eq!(
                            new.lamports, ata_rent,
                            "Source ATA should have the correct lamports after creation"
                        );
                        assert_eq!(
                            new.owner,
                            spl_token_2022_interface::id().to_string(),
                            "Source ATA should be owned by the SPL Token program"
                        );

                        match &new.data {
                            UiAccountData::Json(parsed) => {
                                assert_eq!(
                                    parsed,
                                    &ParsedAccount {
                                        program: "spl-token-2022".into(),
                                        parsed: json!({
                                            "info": {
                                                "extensions": [
                                                    {
                                                        "extension": "immutableOwner"
                                                    }
                                                ],
                                                "isNative": false,
                                                "mint": mint.pubkey().to_string(),
                                                "owner": owner.pubkey().to_string(),
                                                "state": "initialized",
                                                "tokenAmount": {
                                                    "amount": "0",
                                                    "decimals": 2,
                                                    "uiAmount": 0.0,
                                                    "uiAmountString": "0"
                                                }
                                            },
                                            "type": "account"
                                        }),
                                        space: 170
                                    }
                                );
                            }
                            _ => panic!("Expected source ATA data to be JSON"),
                        }
                    }
                    other => {
                        panic!("Expected account state to be Create, got: {:?}", other);
                    }
                }
            }

            // instruction 4: create destination ATA
            {
                let ix_profile = ui_profile_result
                    .instruction_profiles
                    .as_ref()
                    .unwrap()
                    .get(3)
                    .expect("instruction profile should exist");
                assert!(
                    ix_profile.error_message.is_none(),
                    "Profile should succeed, found error: {}",
                    ix_profile.error_message.as_ref().unwrap()
                );

                let account_states = &ix_profile.account_states;

                let UiAccountProfileState::Writable(sender_account_change) = account_states
                    .get(&payer.pubkey())
                    .expect("Payer account state should be present")
                else {
                    panic!("Expected account state to be Writable");
                };

                match sender_account_change {
                    UiAccountChange::Update(before, after) => {
                        assert_eq!(
                            after.lamports,
                            before.lamports - ata_rent,
                            "Payer account should be original balance minus rent"
                        );
                    }
                    other => {
                        panic!("Expected account state to be an Update, got: {:?}", other);
                    }
                }

                let UiAccountProfileState::Writable(mint_account_change) = account_states
                    .get(&mint.pubkey())
                    .expect("Mint account state should be present")
                else {
                    panic!("Expected mint account state to be Writable");
                };
                match mint_account_change {
                    UiAccountChange::Unchanged(mint_account) => {
                        assert!(mint_account.is_some())
                    }
                    other => {
                        panic!("Expected account state to be Unchanged, got: {:?}", other);
                    }
                }

                let UiAccountProfileState::Writable(destination_ata_change) = account_states
                    .get(&destination_ata)
                    .expect("account state should be present")
                else {
                    panic!("Expected account state to be Writable");
                };

                match destination_ata_change {
                    UiAccountChange::Create(new) => {
                        assert_eq!(
                            new.lamports, ata_rent,
                            "Source ATA should have the correct lamports after creation"
                        );
                        assert_eq!(
                            new.owner,
                            spl_token_2022_interface::id().to_string(),
                            "Source ATA should be owned by the SPL Token program"
                        );
                        match &new.data {
                            UiAccountData::Json(parsed) => {
                                assert_eq!(
                                    parsed,
                                    &ParsedAccount {
                                        program: "spl-token-2022".into(),
                                        parsed: json!({
                                            "info": {
                                                "extensions": [
                                                    {
                                                        "extension": "immutableOwner"
                                                    }
                                                ],
                                                "isNative": false,
                                                "mint": mint.pubkey().to_string(),
                                                "owner": recipient.pubkey().to_string(),
                                                "state": "initialized",
                                                "tokenAmount": {
                                                    "amount": "0",
                                                    "decimals": 2,
                                                    "uiAmount": 0.0,
                                                    "uiAmountString": "0"
                                                }
                                            },
                                            "type": "account"
                                        }),
                                        space: 170
                                    }
                                );
                            }
                            _ => panic!("Expected source ATA data to be JSON"),
                        }
                    }
                    other => {
                        panic!("Expected account state to be Create, got: {:?}", other);
                    }
                }
            }

            // instruction 5: mint to
            {
                let ix_profile = ui_profile_result
                    .instruction_profiles
                    .as_ref()
                    .unwrap()
                    .get(4)
                    .expect("instruction profile should exist");
                assert!(
                    ix_profile.error_message.is_none(),
                    "Profile should succeed, found error: {}",
                    ix_profile.error_message.as_ref().unwrap()
                );

                let account_states = &ix_profile.account_states;

                let UiAccountProfileState::Writable(sender_account_change) = account_states
                    .get(&payer.pubkey())
                    .expect("Payer account state should be present")
                else {
                    panic!("Expected account state to be Writable");
                };

                match sender_account_change {
                    UiAccountChange::Unchanged(unchanged) => {
                        assert!(unchanged.is_some(), "Payer account should remain unchanged");
                    }
                    other => {
                        panic!("Expected account state to be Unchanged, got: {:?}", other);
                    }
                }

                let UiAccountProfileState::Writable(mint_account_change) = account_states
                    .get(&mint.pubkey())
                    .expect("Mint account state should be present")
                else {
                    panic!("Expected mint account state to be Writable");
                };
                match mint_account_change {
                    UiAccountChange::Update(before, after) => {
                        assert_eq!(
                            after.lamports, before.lamports,
                            "Lamports should stay the same for mint account"
                        );
                        assert_eq!(
                            after.data,
                            UiAccountData::Json(ParsedAccount {
                                program: "spl-token-2022".into(),
                                parsed: json!({
                                    "info": {
                                        "decimals": 2,
                                        "freezeAuthority": payer.pubkey().to_string(),
                                        "isInitialized": true,
                                        "mintAuthority": payer.pubkey().to_string(),
                                        "supply": "10000",
                                    },
                                    "type": "mint"
                                }),
                                space: 82
                            }),
                            "Data should stay the same for mint account"
                        );
                    }
                    other => {
                        panic!("Expected account state to be Update, got: {:?}", other);
                    }
                }
            }

            assert_eq!(
                ui_profile_result.transaction_profile.compute_units_consumed,
                ui_profile_result
                    .instruction_profiles
                    .as_ref()
                    .unwrap()
                    .iter()
                    .map(|ix| ix.compute_units_consumed)
                    .sum::<u64>(),
            )
        }
        // Get the latest blockhash for the transfer transaction
        let recent_blockhash = client
            .context
            .svm_locker
            .with_svm_reader(|svm_reader| svm_reader.latest_blockhash());

        // Amount of tokens to transfer (0.50 tokens with 2 decimals)
        let transfer_amount = 50;

        // Create transfer_checked instruction to send tokens from source to destination
        let transfer_instruction = transfer_checked(
            &spl_token_2022_interface::id(),     // program id
            &source_ata,                         // source
            &mint.pubkey(),                      // mint
            &destination_ata,                    // destination
            &owner.pubkey(),                     // owner of source
            &[&payer.pubkey(), &owner.pubkey()], // signers
            transfer_amount,                     // amount
            2,                                   // decimals
        )
        .unwrap();

        // Create transaction for transferring tokens
        let transaction = Transaction::new_signed_with_payer(
            &[transfer_instruction],
            Some(&payer.pubkey()),
            &[&payer, &owner],
            recent_blockhash,
        );
        let signature = transaction.signatures[0];
        let (status_tx, _status_rx) = crossbeam_channel::unbounded();
        // Send and confirm transaction
        client
            .context
            .svm_locker
            .process_transaction(&None, transaction.clone().into(), status_tx, true, true)
            .await
            .unwrap();

        {
            let profile_result = client
                .rpc
                .get_transaction_profile(
                    Some(client.context.clone()),
                    UuidOrSignature::Signature(signature),
                    Some(RpcProfileResultConfig {
                        depth: Some(RpcProfileDepth::Instruction),
                        ..Default::default()
                    }),
                )
                .unwrap()
                .value
                .expect("missing profile result for processed transaction");

            assert!(
                profile_result.transaction_profile.error_message.is_none(),
                "Transaction should succeed, found error: {}",
                profile_result
                    .transaction_profile
                    .error_message
                    .as_ref()
                    .unwrap()
            );

            assert_eq!(
                profile_result.instruction_profiles.as_ref().unwrap().len(),
                1
            );

            let ix_profile = profile_result
                .instruction_profiles
                .as_ref()
                .unwrap()
                .first()
                .expect("instruction profile should exist");
            assert!(
                ix_profile.error_message.is_none(),
                "Profile should succeed, found error: {}",
                ix_profile.error_message.as_ref().unwrap()
            );

            let mut account_states = ix_profile.account_states.clone();

            let UiAccountProfileState::Writable(owner_account_change) = account_states
                .swap_remove(&owner.pubkey())
                .expect("account state should be present")
            else {
                panic!("Expected account state to be Writable");
            };

            let UiAccountChange::Unchanged(unchanged) = owner_account_change else {
                panic!(
                    "Expected account state to be Unchanged, got: {:?}",
                    owner_account_change
                );
            };
            assert!(unchanged.is_none(), "Owner account shouldn't exist");

            let UiAccountProfileState::Writable(sender_account_change) = account_states
                .swap_remove(&payer.pubkey())
                .expect("Payer account state should be present")
            else {
                panic!("Expected account state to be Writable");
            };

            match sender_account_change {
                UiAccountChange::Update(before, after) => {
                    assert_eq!(after.lamports, before.lamports - 10000);
                }
                other => {
                    panic!("Expected account state to be an Update, got: {:?}", other);
                }
            }

            let UiAccountProfileState::Readonly = account_states
                .swap_remove(&mint.pubkey())
                .expect("Mint account state should be present")
            else {
                panic!("Expected mint account state to be Readonly");
            };
            let UiAccountProfileState::Readonly = account_states
                .swap_remove(&spl_token_2022_interface::ID)
                .expect("account state should be present")
            else {
                panic!("Expected account state to be Readonly");
            };

            let UiAccountProfileState::Writable(source_ata_change) = account_states
                .swap_remove(&source_ata)
                .expect("account state should be present")
            else {
                panic!("Expected account state to be Writable");
            };

            match source_ata_change {
                UiAccountChange::Update(before, after) => {
                    assert_eq!(
                        after.lamports, before.lamports,
                        "Source ATA lamports should remain unchanged"
                    );
                    assert_eq!(
                        after.data,
                        UiAccountData::Json(ParsedAccount {
                            program: "spl-token-2022".into(),
                            parsed: json!({
                                "info": {
                                    "extensions": [
                                        {
                                            "extension": "immutableOwner"
                                        }
                                    ],
                                    "isNative": false,
                                    "mint": mint.pubkey().to_string(),
                                    "owner": owner.pubkey().to_string(),
                                    "state": "initialized",
                                    "tokenAmount": {
                                        "amount": "9950",
                                        "decimals": 2,
                                        "uiAmount": 99.5,
                                        "uiAmountString": "99.5"
                                    }
                                },
                                "type": "account"
                            }),
                            space: 170
                        }),
                        "Source ATA data should be updated after transfer"
                    );
                }
                other => {
                    panic!("Expected account state to be Update, got: {:?}", other);
                }
            }

            let UiAccountProfileState::Writable(destination_ata_change) = account_states
                .swap_remove(&destination_ata)
                .expect("account state should be present")
            else {
                panic!("Expected account state to be Writable");
            };

            match destination_ata_change {
                UiAccountChange::Update(before, after) => {
                    assert_eq!(
                        after.lamports, before.lamports,
                        "Destination ATA lamports should remain unchanged"
                    );
                    assert_eq!(
                        after.data,
                        UiAccountData::Json(ParsedAccount {
                            program: "spl-token-2022".into(),
                            parsed: json!({
                                "info": {
                                    "extensions": [
                                        {
                                            "extension": "immutableOwner"
                                        }
                                    ],
                                    "isNative": false,
                                    "mint": mint.pubkey().to_string(),
                                    "owner": recipient.pubkey().to_string(),
                                    "state": "initialized",
                                    "tokenAmount": {
                                        "amount": transfer_amount.to_string(),
                                        "decimals": 2,
                                        "uiAmount": 0.5,
                                        "uiAmountString": "0.5"
                                    }
                                },
                                "type": "account"
                            }),
                            space: 170
                        }),
                        "Destination ATA data should be updated after transfer"
                    );
                }
                other => {
                    panic!("Expected account state to be Update, got: {:?}", other);
                }
            }

            assert!(
                account_states.is_empty(),
                "All account states should have been processed, found: {:?}",
                account_states
            );
        }
    }

    fn set_account(client: &TestSetup<SurfnetCheatcodesRpc>, pubkey: &Pubkey, account: &Account) {
        client
            .context
            .svm_locker
            .with_svm_writer(|svm| svm.inner.set_account(*pubkey, account.clone()))
            .expect("Failed to set account");
    }

    fn verify_snapshot_account(
        snapshot: &BTreeMap<String, AccountSnapshot>,
        expected_account_pubkey: &Pubkey,
        expected_account: &Account,
    ) {
        let account = snapshot
            .get(&expected_account_pubkey.to_string())
            .unwrap_or_else(|| {
                panic!(
                    "Account fixture not found for pubkey {}",
                    expected_account_pubkey
                )
            });
        assert_eq!(expected_account.lamports, account.lamports);
        assert_eq!(
            base64::engine::general_purpose::STANDARD.encode(&expected_account.data),
            account.data
        );
        assert_eq!(expected_account.owner.to_string(), account.owner);
        assert_eq!(expected_account.executable, account.executable);
        assert_eq!(expected_account.rent_epoch, account.rent_epoch);
    }

    #[test]
    fn test_export_snapshot() {
        let client = TestSetup::new(SurfnetCheatcodesRpc::empty());

        let pubkey1 = Pubkey::new_unique();
        let account1 = Account {
            lamports: 1_000_000,
            data: vec![1, 2, 3, 4],
            owner: system_program::id(),
            executable: false,
            rent_epoch: 0,
        };

        set_account(&client, &pubkey1, &account1);

        let pubkey2 = Pubkey::new_unique();
        let account2 = Account {
            lamports: 2_000_000,
            data: vec![5, 6, 7, 8, 9],
            owner: system_program::id(),
            executable: false,
            rent_epoch: 0,
        };

        set_account(&client, &pubkey2, &account2);

        let snapshot = client
            .rpc
            .export_snapshot(Some(client.context.clone()), None)
            .expect("Failed to export snapshot")
            .value;

        verify_snapshot_account(&snapshot, &pubkey1, &account1);
        verify_snapshot_account(&snapshot, &pubkey2, &account2);
    }

    #[test]
    fn test_export_snapshot_json_parsed() {
        let client = TestSetup::new(SurfnetCheatcodesRpc::empty());

        let pubkey1 = Pubkey::new_unique();
        println!("Pubkey1: {}", pubkey1);
        let account1 = Account {
            lamports: 1_000_000,
            data: vec![1, 2, 3, 4],
            owner: system_program::id(),
            executable: false,
            rent_epoch: 0,
        };

        set_account(&client, &pubkey1, &account1);

        let mint_pubkey = Pubkey::new_unique();
        println!("Mint Pubkey: {}", mint_pubkey);
        let mint_authority = Pubkey::new_unique();

        let mut mint_data = [0u8; Mint::LEN];
        let mint = Mint {
            mint_authority: COption::Some(mint_authority),
            supply: 1000,
            decimals: 6,
            is_initialized: true,
            freeze_authority: COption::None,
        };
        mint.pack_into_slice(&mut mint_data);

        let mint_account = Account {
            lamports: 1_000_000,
            data: mint_data.to_vec(),
            owner: spl_token_interface::id(),
            executable: false,
            rent_epoch: 0,
        };

        set_account(&client, &mint_pubkey, &mint_account);

        let snapshot = client
            .rpc
            .export_snapshot(
                Some(client.context.clone()),
                Some(ExportSnapshotConfig {
                    include_parsed_accounts: Some(true),
                    filter: None,
                    scope: ExportSnapshotScope::Network,
                }),
            )
            .expect("Failed to export snapshot")
            .value;

        verify_snapshot_account(&snapshot, &pubkey1, &account1);
        let actual_account1 = snapshot
            .get(&pubkey1.to_string())
            .expect("Account fixture not found");
        assert!(
            actual_account1.parsed_data.is_none(),
            "Account1 should not have parsed data"
        );

        verify_snapshot_account(&snapshot, &mint_pubkey, &mint_account);
        let mint_snapshot = snapshot
            .get(&mint_pubkey.to_string())
            .expect("Mint account snapshot not found");
        let parsed = mint_snapshot
            .parsed_data
            .as_ref()
            .expect("Parsed data should be present");

        assert_eq!(parsed.program, "spl-token");
        assert_eq!(parsed.space, Mint::LEN as u64);

        let parsed_info = parsed
            .parsed
            .as_object()
            .expect("Parsed data should be an object");
        let info = parsed_info
            .get("info")
            .expect("Parsed data should have info field")
            .as_object()
            .expect("Info field should be an object");
        assert_eq!(
            info.get("mintAuthority")
                .and_then(|v| v.as_str())
                .expect("mintAuthority should be a string"),
            mint_authority.to_string()
        );
    }

    #[test]
    fn test_export_snapshot_pre_transaction() {
        use std::collections::HashMap;

        use solana_signature::Signature;
        use surfpool_types::{ProfileResult, types::KeyedProfileResult};

        let client = TestSetup::new(SurfnetCheatcodesRpc::empty());

        // Create several accounts in the network
        let account1_pubkey = Pubkey::new_unique();
        let account1 = Account {
            lamports: 1_000_000,
            data: vec![1, 2, 3, 4],
            owner: system_program::id(),
            executable: false,
            rent_epoch: 0,
        };
        set_account(&client, &account1_pubkey, &account1);

        let account2_pubkey = Pubkey::new_unique();
        let account2 = Account {
            lamports: 2_000_000,
            data: vec![5, 6, 7, 8],
            owner: system_program::id(),
            executable: false,
            rent_epoch: 0,
        };
        set_account(&client, &account2_pubkey, &account2);

        let account3_pubkey = Pubkey::new_unique();
        let account3 = Account {
            lamports: 3_000_000,
            data: vec![9, 10, 11, 12],
            owner: system_program::id(),
            executable: false,
            rent_epoch: 0,
        };
        set_account(&client, &account3_pubkey, &account3);

        // Create a mock transaction profile that only touches account1 and account2
        let signature = Signature::new_unique();
        let mut pre_execution_capture = BTreeMap::new();
        pre_execution_capture.insert(account1_pubkey, Some(account1.clone()));
        pre_execution_capture.insert(account2_pubkey, Some(account2.clone()));

        let mut post_execution_capture = BTreeMap::new();
        let mut modified_account1 = account1.clone();
        modified_account1.lamports = 500_000;
        post_execution_capture.insert(account1_pubkey, Some(modified_account1.clone()));
        let mut modified_account2 = account2.clone();
        modified_account2.lamports = 2_500_000;
        post_execution_capture.insert(account2_pubkey, Some(modified_account2.clone()));

        let profile = ProfileResult {
            pre_execution_capture,
            post_execution_capture,
            compute_units_consumed: 1000,
            log_messages: None,
            error_message: None,
        };

        let keyed_profile = KeyedProfileResult::new(
            1,
            UuidOrSignature::Signature(signature),
            None,
            profile,
            HashMap::new(),
        );

        // Insert the profile into executed_transaction_profiles
        client.context.svm_locker.with_svm_writer(|svm| {
            svm.executed_transaction_profiles
                .store(signature.to_string(), keyed_profile)
                .unwrap();
        });

        // Export snapshot with PreTransaction scope
        let snapshot = client
            .rpc
            .export_snapshot(
                Some(client.context.clone()),
                Some(ExportSnapshotConfig {
                    include_parsed_accounts: Some(false),
                    filter: None,
                    scope: ExportSnapshotScope::PreTransaction(signature.to_string()),
                }),
            )
            .expect("Failed to export snapshot")
            .value;

        // Verify that only account1 and account2 are in the snapshot
        assert!(
            snapshot.contains_key(&account1_pubkey.to_string()),
            "Snapshot should contain account1 (touched by transaction)"
        );
        assert!(
            snapshot.contains_key(&account2_pubkey.to_string()),
            "Snapshot should contain account2 (touched by transaction)"
        );
        assert!(
            !snapshot.contains_key(&account3_pubkey.to_string()),
            "Snapshot should NOT contain account3 (not touched by transaction)"
        );

        // Verify the accounts have the PRE-EXECUTION state (original values, not modified)
        verify_snapshot_account(&snapshot, &account1_pubkey, &account1);
        verify_snapshot_account(&snapshot, &account2_pubkey, &account2);

        // Double-check that we're NOT getting the post-execution values
        let snapshot_account1 = snapshot
            .get(&account1_pubkey.to_string())
            .expect("Account1 should be in snapshot");
        assert_eq!(
            snapshot_account1.lamports, 1_000_000,
            "Account1 should have pre-execution lamports (1M), not post-execution (500K)"
        );

        let snapshot_account2 = snapshot
            .get(&account2_pubkey.to_string())
            .expect("Account2 should be in snapshot");
        assert_eq!(
            snapshot_account2.lamports, 2_000_000,
            "Account2 should have pre-execution lamports (2M), not post-execution (2.5M)"
        );

        // Verify account count
        // Note: The snapshot may contain more accounts if system accounts are included
        // but we verify that at least our touched accounts are there and untouched ones are not
        println!(
            "Snapshot contains {} accounts (expected at least 2)",
            snapshot.len()
        );
    }

    #[test]
    fn test_export_snapshot_filtering() {
        let system_account_pubkey = Pubkey::new_unique();
        println!("System Account Pubkey: {}", system_account_pubkey);
        let excluded_system_account_pubkey = Pubkey::new_unique();
        println!(
            "Excluded System Account Pubkey: {}",
            excluded_system_account_pubkey
        );
        let program_account_pubkey = Pubkey::new_unique();
        println!("Program Account Pubkey: {}", program_account_pubkey);
        let included_program_account_pubkey = Pubkey::new_unique();
        println!(
            "Included Program Account Pubkey: {}",
            included_program_account_pubkey
        );

        let client = TestSetup::new(SurfnetCheatcodesRpc::empty());

        let system_account = Account {
            lamports: 1_000_000,
            data: vec![1, 2, 3, 4],
            owner: system_program::id(),
            executable: false,
            rent_epoch: 0,
        };
        set_account(&client, &system_account_pubkey, &system_account);
        set_account(&client, &excluded_system_account_pubkey, &system_account);

        let program_account = Account {
            lamports: 2_000_000,
            data: vec![5, 6, 7, 8, 9],
            owner: solana_sdk_ids::bpf_loader_upgradeable::id(),
            executable: false,
            rent_epoch: 0,
        };
        set_account(&client, &program_account_pubkey, &program_account);
        set_account(&client, &included_program_account_pubkey, &program_account);

        let snapshot = client
            .rpc
            .export_snapshot(Some(client.context.clone()), None)
            .expect("Failed to export snapshot")
            .value;
        assert!(
            !snapshot.contains_key(&program_account_pubkey.to_string()),
            "Program account should be excluded by default"
        );
        assert!(
            !snapshot.contains_key(&included_program_account_pubkey.to_string()),
            "Program account should be excluded by default"
        );
        let snapshot = client
            .rpc
            .export_snapshot(
                Some(client.context.clone()),
                Some(ExportSnapshotConfig {
                    filter: Some(ExportSnapshotFilter {
                        include_accounts: Some(vec![included_program_account_pubkey.to_string()]),
                        ..Default::default()
                    }),
                    ..Default::default()
                }),
            )
            .expect("Failed to export snapshot")
            .value;
        assert!(
            !snapshot.contains_key(&program_account_pubkey.to_string()),
            "Program account should be excluded by default"
        );
        assert!(
            snapshot.contains_key(&included_program_account_pubkey.to_string()),
            "Program account should be included when explicitly listed"
        );

        let snapshot = client
            .rpc
            .export_snapshot(
                Some(client.context.clone()),
                Some(ExportSnapshotConfig {
                    filter: Some(ExportSnapshotFilter {
                        include_program_accounts: Some(true),
                        exclude_accounts: Some(vec![excluded_system_account_pubkey.to_string()]),
                        ..Default::default()
                    }),
                    ..Default::default()
                }),
            )
            .expect("Failed to export snapshot")
            .value;

        assert!(
            snapshot.contains_key(&program_account_pubkey.to_string()),
            "Program account should be included when filter is set"
        );
        assert!(
            snapshot.contains_key(&included_program_account_pubkey.to_string()),
            "Included program account should be present"
        );
        assert!(
            snapshot.contains_key(&system_account_pubkey.to_string()),
            "System account should be present"
        );
        assert!(
            !snapshot.contains_key(&excluded_system_account_pubkey.to_string()),
            "Excluded system account should not be present"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_write_program_creates_accounts_automatically() {
        // Test that both program and program data accounts are created if they don't exist
        let client = TestSetup::new(SurfnetCheatcodesRpc::empty());
        let program_id = Keypair::new();

        // Verify accounts don't exist initially
        let program_data_address =
            solana_loader_v3_interface::get_program_data_address(&program_id.pubkey());

        let program_account_before = client.context.svm_locker.with_svm_reader(|svm_reader| {
            svm_reader.inner.get_account(&program_id.pubkey()).unwrap()
        });
        assert!(
            program_account_before.is_none(),
            "Program account should not exist initially"
        );

        // Write some data
        let program_data = vec![0xDE, 0xAD, 0xBE, 0xEF];
        let result = client
            .rpc
            .write_program(
                Some(client.context.clone()),
                program_id.pubkey().to_string(),
                hex::encode(&program_data),
                0,
                None,
            )
            .await;

        assert!(
            result.is_ok(),
            "Failed to write program: {:?}",
            result.err()
        );

        // Verify program account was created
        let program_account = client.context.svm_locker.with_svm_reader(|svm_reader| {
            svm_reader.inner.get_account(&program_id.pubkey()).unwrap()
        });
        assert!(
            program_account.is_some(),
            "Program account should be created"
        );

        let program_account = program_account.unwrap();
        assert_eq!(
            program_account.owner,
            solana_sdk_ids::bpf_loader_upgradeable::id()
        );
        assert!(
            program_account.executable,
            "Program account should be executable"
        );

        // Verify program data account was created
        let program_data_account = client.context.svm_locker.with_svm_reader(|svm_reader| {
            svm_reader.inner.get_account(&program_data_address).unwrap()
        });
        assert!(
            program_data_account.is_some(),
            "Program data account should be created"
        );

        let program_data_account = program_data_account.unwrap();
        assert_eq!(
            program_data_account.owner,
            solana_sdk_ids::bpf_loader_upgradeable::id()
        );
        assert!(
            !program_data_account.executable,
            "Program data account should not be executable"
        );

        println!("✅ Both accounts created successfully");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_write_program_single_chunk_small() {
        // Test writing a small program in a single write
        let client = TestSetup::new(SurfnetCheatcodesRpc::empty());
        let program_id = Keypair::new();

        let program_data = vec![0x01, 0x02, 0x03, 0x04, 0x05];
        let data_hex = hex::encode(&program_data);

        let result = client
            .rpc
            .write_program(
                Some(client.context.clone()),
                program_id.pubkey().to_string(),
                data_hex,
                0,
                None,
            )
            .await;

        assert!(
            result.is_ok(),
            "Failed to write program: {:?}",
            result.err()
        );

        // Verify the data was written correctly
        let program_data_address =
            solana_loader_v3_interface::get_program_data_address(&program_id.pubkey());
        let account = client.context.svm_locker.with_svm_reader(|svm_reader| {
            svm_reader
                .inner
                .get_account(&program_data_address)
                .unwrap()
                .unwrap()
        });

        let metadata_size =
            solana_loader_v3_interface::state::UpgradeableLoaderState::size_of_programdata_metadata(
            );
        let written_data = &account.data[metadata_size..metadata_size + program_data.len()];
        assert_eq!(
            written_data, &program_data,
            "Written data should match input"
        );

        println!("✅ Small program written correctly");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_write_program_single_chunk_large() {
        // Test writing a large program (1MB) in a single write
        let client = TestSetup::new(SurfnetCheatcodesRpc::empty());
        let program_id = Keypair::new();

        let program_data = vec![0xAB; 1024 * 1024]; // 1 MB
        let data_hex = hex::encode(&program_data);

        let result = client
            .rpc
            .write_program(
                Some(client.context.clone()),
                program_id.pubkey().to_string(),
                data_hex,
                0,
                None,
            )
            .await;

        assert!(
            result.is_ok(),
            "Failed to write large program: {:?}",
            result.err()
        );

        // Verify the data was written
        let program_data_address =
            solana_loader_v3_interface::get_program_data_address(&program_id.pubkey());
        let account = client.context.svm_locker.with_svm_reader(|svm_reader| {
            svm_reader
                .inner
                .get_account(&program_data_address)
                .unwrap()
                .unwrap()
        });

        let metadata_size =
            solana_loader_v3_interface::state::UpgradeableLoaderState::size_of_programdata_metadata(
            );
        assert_eq!(
            account.data.len(),
            metadata_size + program_data.len(),
            "Account should have correct size"
        );

        println!("✅ Large program (1MB) written successfully");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_write_program_multiple_sequential_chunks() {
        // Test writing a program in multiple sequential chunks
        let client = TestSetup::new(SurfnetCheatcodesRpc::empty());
        let program_id = Keypair::new();

        let chunks = vec![
            (vec![0x01; 1024], 0),    // First 1KB at offset 0
            (vec![0x02; 1024], 1024), // Second 1KB at offset 1024
            (vec![0x03; 1024], 2048), // Third 1KB at offset 2048
            (vec![0x04; 512], 3072),  // Last 512 bytes at offset 3072
        ];

        for (i, (chunk_data, offset)) in chunks.iter().enumerate() {
            let result = client
                .rpc
                .write_program(
                    Some(client.context.clone()),
                    program_id.pubkey().to_string(),
                    hex::encode(chunk_data),
                    *offset,
                    None,
                )
                .await;

            assert!(
                result.is_ok(),
                "Failed to write chunk {} at offset {}: {:?}",
                i,
                offset,
                result.err()
            );
        }

        // Verify all chunks were written correctly
        let program_data_address =
            solana_loader_v3_interface::get_program_data_address(&program_id.pubkey());
        let account = client.context.svm_locker.with_svm_reader(|svm_reader| {
            svm_reader
                .inner
                .get_account(&program_data_address)
                .unwrap()
                .unwrap()
        });

        let metadata_size =
            solana_loader_v3_interface::state::UpgradeableLoaderState::size_of_programdata_metadata(
            );

        // Verify each chunk
        for (chunk_data, offset) in chunks {
            let start = metadata_size + offset as usize;
            let end = start + chunk_data.len();
            let written = &account.data[start..end];
            assert_eq!(
                written,
                &chunk_data[..],
                "Chunk at offset {} should match",
                offset
            );
        }

        println!("✅ Multiple sequential chunks written correctly");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_write_program_non_sequential_chunks() {
        // Test writing chunks out of order (backwards)
        let client = TestSetup::new(SurfnetCheatcodesRpc::empty());
        let program_id = Keypair::new();

        let chunks = vec![
            (vec![0x03; 512], 2048),  // Write third chunk first
            (vec![0x01; 1024], 0),    // Write first chunk second
            (vec![0x02; 1024], 1024), // Write second chunk last
        ];

        for (chunk_data, offset) in chunks.iter() {
            let result = client
                .rpc
                .write_program(
                    Some(client.context.clone()),
                    program_id.pubkey().to_string(),
                    hex::encode(chunk_data),
                    *offset,
                    None,
                )
                .await;

            assert!(
                result.is_ok(),
                "Failed at offset {}: {:?}",
                offset,
                result.err()
            );
        }

        // Verify data integrity
        let program_data_address =
            solana_loader_v3_interface::get_program_data_address(&program_id.pubkey());
        let account = client.context.svm_locker.with_svm_reader(|svm_reader| {
            svm_reader
                .inner
                .get_account(&program_data_address)
                .unwrap()
                .unwrap()
        });

        let metadata_size =
            solana_loader_v3_interface::state::UpgradeableLoaderState::size_of_programdata_metadata(
            );

        // Check first chunk
        assert_eq!(
            &account.data[metadata_size..metadata_size + 1024],
            &vec![0x01; 1024][..]
        );
        // Check second chunk
        assert_eq!(
            &account.data[metadata_size + 1024..metadata_size + 2048],
            &vec![0x02; 1024][..]
        );
        // Check third chunk
        assert_eq!(
            &account.data[metadata_size + 2048..metadata_size + 2560],
            &vec![0x03; 512][..]
        );

        println!("✅ Non-sequential chunks written correctly");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_write_program_overlapping_writes() {
        // Test that overlapping writes correctly overwrite previous data
        let client = TestSetup::new(SurfnetCheatcodesRpc::empty());
        let program_id = Keypair::new();

        // Write initial data
        let initial_data = vec![0xFF; 1024];
        client
            .rpc
            .write_program(
                Some(client.context.clone()),
                program_id.pubkey().to_string(),
                hex::encode(&initial_data),
                0,
                None,
            )
            .await
            .unwrap();

        // Overwrite middle section
        let overwrite_data = vec![0xAA; 512];
        client
            .rpc
            .write_program(
                Some(client.context.clone()),
                program_id.pubkey().to_string(),
                hex::encode(&overwrite_data),
                256, // Start in the middle
                None,
            )
            .await
            .unwrap();

        // Verify the result
        let program_data_address =
            solana_loader_v3_interface::get_program_data_address(&program_id.pubkey());
        let account = client.context.svm_locker.with_svm_reader(|svm_reader| {
            svm_reader
                .inner
                .get_account(&program_data_address)
                .unwrap()
                .unwrap()
        });

        let metadata_size =
            solana_loader_v3_interface::state::UpgradeableLoaderState::size_of_programdata_metadata(
            );

        // First 256 bytes should be 0xFF
        assert_eq!(
            &account.data[metadata_size..metadata_size + 256],
            &vec![0xFF; 256][..]
        );
        // Middle 512 bytes should be 0xAA
        assert_eq!(
            &account.data[metadata_size + 256..metadata_size + 768],
            &vec![0xAA; 512][..]
        );
        // Last 256 bytes should be 0xFF
        assert_eq!(
            &account.data[metadata_size + 768..metadata_size + 1024],
            &vec![0xFF; 256][..]
        );

        println!("✅ Overlapping writes handled correctly");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_write_program_zero_offset() {
        // Test writing at offset 0 (should write immediately after metadata)
        let client = TestSetup::new(SurfnetCheatcodesRpc::empty());
        let program_id = Keypair::new();

        let data = vec![0x42; 128];
        let result = client
            .rpc
            .write_program(
                Some(client.context.clone()),
                program_id.pubkey().to_string(),
                hex::encode(&data),
                0,
                None,
            )
            .await;

        assert!(result.is_ok());

        let program_data_address =
            solana_loader_v3_interface::get_program_data_address(&program_id.pubkey());
        let account = client.context.svm_locker.with_svm_reader(|svm_reader| {
            svm_reader
                .inner
                .get_account(&program_data_address)
                .unwrap()
                .unwrap()
        });

        let metadata_size =
            solana_loader_v3_interface::state::UpgradeableLoaderState::size_of_programdata_metadata(
            );
        assert_eq!(&account.data[metadata_size..metadata_size + 128], &data[..]);

        println!("✅ Write at offset 0 works correctly");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_write_program_large_offset() {
        // Test writing at a large offset (account should expand)
        let client = TestSetup::new(SurfnetCheatcodesRpc::empty());
        let program_id = Keypair::new();

        let large_offset = 1024 * 1024; // 1 MB offset
        let data = vec![0x99; 256];

        let result = client
            .rpc
            .write_program(
                Some(client.context.clone()),
                program_id.pubkey().to_string(),
                hex::encode(&data),
                large_offset,
                None,
            )
            .await;

        assert!(result.is_ok(), "Should handle large offset");

        let program_data_address =
            solana_loader_v3_interface::get_program_data_address(&program_id.pubkey());
        let account = client.context.svm_locker.with_svm_reader(|svm_reader| {
            svm_reader
                .inner
                .get_account(&program_data_address)
                .unwrap()
                .unwrap()
        });

        let metadata_size =
            solana_loader_v3_interface::state::UpgradeableLoaderState::size_of_programdata_metadata(
            );
        let expected_size = metadata_size + large_offset as usize + data.len();
        assert_eq!(
            account.data.len(),
            expected_size,
            "Account should expand to fit data"
        );

        // Verify data at the large offset
        let start = metadata_size + large_offset as usize;
        assert_eq!(&account.data[start..start + 256], &data[..]);

        println!("✅ Large offset handled with account expansion");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_write_program_empty_data() {
        // Test writing empty data (should succeed but not write anything)
        let client = TestSetup::new(SurfnetCheatcodesRpc::empty());
        let program_id = Keypair::new();

        let result = client
            .rpc
            .write_program(
                Some(client.context.clone()),
                program_id.pubkey().to_string(),
                hex::encode(&[]),
                0,
                None,
            )
            .await;

        assert!(result.is_ok(), "Should handle empty data");

        println!("✅ Empty data handled correctly");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_write_program_single_byte() {
        // Test writing a single byte
        let client = TestSetup::new(SurfnetCheatcodesRpc::empty());
        let program_id = Keypair::new();

        let data = vec![0x42];
        let result = client
            .rpc
            .write_program(
                Some(client.context.clone()),
                program_id.pubkey().to_string(),
                hex::encode(&data),
                0,
                None,
            )
            .await;

        assert!(result.is_ok());

        let program_data_address =
            solana_loader_v3_interface::get_program_data_address(&program_id.pubkey());
        let account = client.context.svm_locker.with_svm_reader(|svm_reader| {
            svm_reader
                .inner
                .get_account(&program_data_address)
                .unwrap()
                .unwrap()
        });

        let metadata_size =
            solana_loader_v3_interface::state::UpgradeableLoaderState::size_of_programdata_metadata(
            );
        assert_eq!(account.data[metadata_size], 0x42);

        println!("✅ Single byte write works");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_write_program_invalid_program_id() {
        // Test with invalid program ID
        let client = TestSetup::new(SurfnetCheatcodesRpc::empty());

        let result = client
            .rpc
            .write_program(
                Some(client.context.clone()),
                "not_a_valid_pubkey".to_string(),
                "deadbeef".to_string(),
                0,
                None,
            )
            .await;

        assert!(result.is_err(), "Should fail with invalid program ID");
        assert!(
            result.unwrap_err().to_string().contains("Invalid pubkey"),
            "Error should mention invalid pubkey"
        );

        println!("✅ Invalid program ID rejected");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_write_program_invalid_hex_data() {
        // Test with invalid hex encoding
        let client = TestSetup::new(SurfnetCheatcodesRpc::empty());
        let program_id = Keypair::new();

        let invalid_hex_strings = vec![
            "not_hex_at_all",
            "GHIJKLMN",
            "0x123", // odd length
            "12 34", // contains space
        ];

        for invalid_hex in invalid_hex_strings {
            let result = client
                .rpc
                .write_program(
                    Some(client.context.clone()),
                    program_id.pubkey().to_string(),
                    invalid_hex.to_string(),
                    0,
                    None,
                )
                .await;

            assert!(
                result.is_err(),
                "Should fail with invalid hex: {}",
                invalid_hex
            );
            assert!(
                result.unwrap_err().to_string().contains("Invalid hex"),
                "Error should mention invalid hex"
            );
        }

        println!("✅ Invalid hex data rejected");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_write_program_rent_exemption() {
        // Test that rent exemption is maintained when account expands
        let client = TestSetup::new(SurfnetCheatcodesRpc::empty());
        let program_id = Keypair::new();

        // Write initial small data
        let small_data = vec![0x01; 128];
        client
            .rpc
            .write_program(
                Some(client.context.clone()),
                program_id.pubkey().to_string(),
                hex::encode(&small_data),
                0,
                None,
            )
            .await
            .unwrap();

        let program_data_address =
            solana_loader_v3_interface::get_program_data_address(&program_id.pubkey());

        let initial_lamports = client.context.svm_locker.with_svm_reader(|svm_reader| {
            svm_reader
                .inner
                .get_account(&program_data_address)
                .unwrap()
                .unwrap()
                .lamports
        });

        // Write at large offset to expand account
        let large_data = vec![0x02; 1024];
        client
            .rpc
            .write_program(
                Some(client.context.clone()),
                program_id.pubkey().to_string(),
                hex::encode(&large_data),
                10240, // Large offset
                None,
            )
            .await
            .unwrap();

        let final_lamports = client.context.svm_locker.with_svm_reader(|svm_reader| {
            svm_reader
                .inner
                .get_account(&program_data_address)
                .unwrap()
                .unwrap()
                .lamports
        });

        assert!(
            final_lamports > initial_lamports,
            "Lamports should increase to maintain rent exemption"
        );

        // Verify rent exemption
        let account = client.context.svm_locker.with_svm_reader(|svm_reader| {
            svm_reader
                .inner
                .get_account(&program_data_address)
                .unwrap()
                .unwrap()
        });

        let required_lamports = client.context.svm_locker.with_svm_reader(|svm_reader| {
            svm_reader
                .inner
                .minimum_balance_for_rent_exemption(account.data.len())
        });

        assert_eq!(
            account.lamports, required_lamports,
            "Account should have exact rent-exempt lamports"
        );

        println!("✅ Rent exemption maintained during expansion");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_write_program_account_ownership() {
        // Test that created accounts have correct ownership
        let client = TestSetup::new(SurfnetCheatcodesRpc::empty());
        let program_id = Keypair::new();
        let authority = Keypair::new();

        let data = vec![0xAB; 64];
        client
            .rpc
            .write_program(
                Some(client.context.clone()),
                program_id.pubkey().to_string(),
                hex::encode(&data),
                0,
                Some(authority.pubkey().to_string()),
            )
            .await
            .unwrap();

        let program_data_address =
            solana_loader_v3_interface::get_program_data_address(&program_id.pubkey());

        // Check program account ownership
        let program_account = client.context.svm_locker.with_svm_reader(|svm_reader| {
            svm_reader
                .inner
                .get_account(&program_id.pubkey())
                .unwrap()
                .unwrap()
        });
        assert_eq!(
            program_account.owner,
            solana_sdk_ids::bpf_loader_upgradeable::id(),
            "Program account should be owned by upgradeable loader"
        );
        assert!(
            program_account.executable,
            "Program account should be executable"
        );

        // Check program data account ownership
        let program_data_account = client.context.svm_locker.with_svm_reader(|svm_reader| {
            svm_reader
                .inner
                .get_account(&program_data_address)
                .unwrap()
                .unwrap()
        });
        assert_eq!(
            program_data_account.owner,
            solana_sdk_ids::bpf_loader_upgradeable::id(),
            "Program data account should be owned by upgradeable loader"
        );
        assert!(
            !program_data_account.executable,
            "Program data account should not be executable"
        );

        // Check program authority

        let Ok(solana_loader_v3_interface::state::UpgradeableLoaderState::ProgramData {
            slot: _,
            upgrade_authority_address,
        }) = bincode::deserialize::<solana_loader_v3_interface::state::UpgradeableLoaderState>(
            &program_data_account.data,
        )
        else {
            panic!("Program data account has incorrect state");
        };

        assert_eq!(
            upgrade_authority_address,
            Some(authority.pubkey()),
            "Upgrade authority should match"
        );

        println!("✅ Account ownership is correct");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_write_program_metadata_preservation() {
        // Test that program data account metadata is preserved across writes
        let client = TestSetup::new(SurfnetCheatcodesRpc::empty());
        let program_id = Keypair::new();

        // First write
        client
            .rpc
            .write_program(
                Some(client.context.clone()),
                program_id.pubkey().to_string(),
                hex::encode(&vec![0x01; 128]),
                0,
                None,
            )
            .await
            .unwrap();

        let program_data_address =
            solana_loader_v3_interface::get_program_data_address(&program_id.pubkey());

        // Get initial metadata
        let initial_account = client.context.svm_locker.with_svm_reader(|svm_reader| {
            svm_reader
                .inner
                .get_account(&program_data_address)
                .unwrap()
                .unwrap()
        });

        let metadata_size =
            solana_loader_v3_interface::state::UpgradeableLoaderState::size_of_programdata_metadata(
            );
        let initial_metadata = initial_account.data[..metadata_size].to_vec();

        // Second write (should preserve metadata)
        client
            .rpc
            .write_program(
                Some(client.context.clone()),
                program_id.pubkey().to_string(),
                hex::encode(&vec![0x02; 256]),
                128,
                None,
            )
            .await
            .unwrap();

        // Verify metadata is preserved
        let final_account = client.context.svm_locker.with_svm_reader(|svm_reader| {
            svm_reader
                .inner
                .get_account(&program_data_address)
                .unwrap()
                .unwrap()
        });

        let final_metadata = final_account.data[..metadata_size].to_vec();
        assert_eq!(
            initial_metadata, final_metadata,
            "Metadata should be preserved"
        );

        println!("✅ Metadata preserved across writes");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_write_program_idempotent() {
        // Test that writing the same data twice produces the same result
        let client = TestSetup::new(SurfnetCheatcodesRpc::empty());
        let program_id = Keypair::new();

        let data = vec![0x55; 512];
        let offset = 100;

        // First write
        client
            .rpc
            .write_program(
                Some(client.context.clone()),
                program_id.pubkey().to_string(),
                hex::encode(&data),
                offset,
                None,
            )
            .await
            .unwrap();

        let program_data_address =
            solana_loader_v3_interface::get_program_data_address(&program_id.pubkey());

        let first_account = client.context.svm_locker.with_svm_reader(|svm_reader| {
            svm_reader
                .inner
                .get_account(&program_data_address)
                .unwrap()
                .unwrap()
        });

        // Second write (same data, same offset)
        client
            .rpc
            .write_program(
                Some(client.context.clone()),
                program_id.pubkey().to_string(),
                hex::encode(&data),
                offset,
                None,
            )
            .await
            .unwrap();

        let second_account = client.context.svm_locker.with_svm_reader(|svm_reader| {
            svm_reader
                .inner
                .get_account(&program_data_address)
                .unwrap()
                .unwrap()
        });

        assert_eq!(
            first_account.data, second_account.data,
            "Data should be identical"
        );
        assert_eq!(
            first_account.lamports, second_account.lamports,
            "Lamports should be identical"
        );

        println!("✅ Writes are idempotent");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_write_program_context_slot() {
        // Test that response context contains valid slot
        let client = TestSetup::new(SurfnetCheatcodesRpc::empty());
        let program_id = Keypair::new();

        let result = client
            .rpc
            .write_program(
                Some(client.context.clone()),
                program_id.pubkey().to_string(),
                hex::encode(&vec![0x42; 64]),
                0,
                None,
            )
            .await
            .unwrap();

        assert!(result.context.slot > 0, "Context slot should be valid");

        println!("✅ Response context is valid");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_write_program_small_no_minimum_program_artifacts() {
        // Regression test: writing a program smaller than minimum_program.so (3312 bytes)
        // should not leave leftover minimum_program.so bytes in the account.
        let client = TestSetup::new(SurfnetCheatcodesRpc::empty());
        let program_id = Keypair::new();

        let program_data = vec![0xAB; 100];
        let result = client
            .rpc
            .write_program(
                Some(client.context.clone()),
                program_id.pubkey().to_string(),
                hex::encode(&program_data),
                0,
                None,
            )
            .await;

        assert!(
            result.is_ok(),
            "Failed to write program: {:?}",
            result.err()
        );

        let program_data_address =
            solana_loader_v3_interface::get_program_data_address(&program_id.pubkey());
        let account = client.context.svm_locker.with_svm_reader(|svm_reader| {
            svm_reader
                .inner
                .get_account(&program_data_address)
                .unwrap()
                .unwrap()
        });

        let metadata_size =
            solana_loader_v3_interface::state::UpgradeableLoaderState::size_of_programdata_metadata(
            );

        // Account data length should be exactly metadata + program data, not metadata + 3312
        assert_eq!(
            account.data.len(),
            metadata_size + 100,
            "Account data length should be metadata_size ({}) + 100 = {}, but was {}",
            metadata_size,
            metadata_size + 100,
            account.data.len()
        );

        // Verify written content matches exactly
        let written_data = &account.data[metadata_size..];
        assert_eq!(
            written_data, &program_data,
            "Written data should match exactly"
        );

        // Verify no trailing non-zero bytes beyond written data
        assert!(
            account.data[metadata_size + 100..].is_empty(),
            "There should be no trailing bytes beyond the written data"
        );

        println!("✅ Small program has no minimum_program.so artifacts");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_write_program_exact_account_size() {
        // Regression test: verify account size is exactly correct for various data sizes,
        // including sizes around the minimum_program.so boundary (3312 bytes).
        let client = TestSetup::new(SurfnetCheatcodesRpc::empty());

        let metadata_size =
            solana_loader_v3_interface::state::UpgradeableLoaderState::size_of_programdata_metadata(
            );

        for data_len in [1usize, 100, 3311, 3312, 3313, 5000] {
            let program_id = Keypair::new();
            let program_data: Vec<u8> = (0..data_len).map(|i| (i % 256) as u8).collect();

            let result = client
                .rpc
                .write_program(
                    Some(client.context.clone()),
                    program_id.pubkey().to_string(),
                    hex::encode(&program_data),
                    0,
                    None,
                )
                .await;

            assert!(
                result.is_ok(),
                "Failed to write program of size {}: {:?}",
                data_len,
                result.err()
            );

            let program_data_address =
                solana_loader_v3_interface::get_program_data_address(&program_id.pubkey());
            let account = client.context.svm_locker.with_svm_reader(|svm_reader| {
                svm_reader
                    .inner
                    .get_account(&program_data_address)
                    .unwrap()
                    .unwrap()
            });

            assert_eq!(
                account.data.len(),
                metadata_size + data_len,
                "For data_len={}, account data length should be {} but was {}",
                data_len,
                metadata_size + data_len,
                account.data.len()
            );

            let written_data = &account.data[metadata_size..metadata_size + data_len];
            assert_eq!(
                written_data, &program_data,
                "For data_len={}, written content should match exactly",
                data_len
            );
        }

        println!("✅ All program sizes produce exact account sizes");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_write_program_execution_uses_written_bytes_not_noop() {
        // Regression test: after write_program, executing the program should use
        // the written bytes, not the noop placeholder from init_programdata_account.
        let client = TestSetup::new(SurfnetCheatcodesRpc::empty());
        let program_id = Keypair::new();

        // Create an "error program" ELF: identical to noop but returns r0=1 (error)
        // instead of r0=0 (success). This lets us distinguish noop vs real execution.
        let mut error_program_elf = crate::surfnet::noop_program::NOOP_PROGRAM_ELF.to_vec();
        // Byte 124 is the first byte of the imm field in `mov64 r0, 0` at .text offset.
        // Changing it to 1 makes the instruction `mov64 r0, 1` (program returns error).
        error_program_elf[124] = 0x01;

        // Write the error program
        let result = client
            .rpc
            .write_program(
                Some(client.context.clone()),
                program_id.pubkey().to_string(),
                hex::encode(&error_program_elf),
                0,
                None,
            )
            .await;
        assert!(
            result.is_ok(),
            "Failed to write program: {:?}",
            result.err()
        );

        // Create a payer and fund it
        let payer = Keypair::new();
        client
            .context
            .svm_locker
            .airdrop(&payer.pubkey(), 1_000_000_000)
            .unwrap()
            .unwrap();

        // Build a transaction invoking the written program
        let recent_blockhash = client
            .context
            .svm_locker
            .with_svm_reader(|svm_reader| svm_reader.latest_blockhash());
        // Build a minimal instruction that invokes the written program
        let invoke_ix = solana_instruction::Instruction {
            program_id: program_id.pubkey(),
            accounts: vec![],
            data: vec![],
        };
        let message = solana_message::Message::new_with_blockhash(
            &[invoke_ix],
            Some(&payer.pubkey()),
            &recent_blockhash,
        );
        let tx = VersionedTransaction::try_new(
            solana_message::VersionedMessage::Legacy(message),
            &[&payer],
        )
        .unwrap();

        // Simulate the transaction
        let sim_result = client.context.svm_locker.simulate_transaction(tx, false);

        // The error program returns r0=1, which should cause an InstructionError.
        // If the noop (r0=0) is still cached, this would incorrectly succeed.
        assert!(
            sim_result.is_err(),
            "Transaction should fail because the written program returns error (r0=1). \
             If it succeeded, the noop placeholder is still being executed instead of \
             the written program bytes."
        );
    }

    fn invoke_program(
        client: &TestSetup<SurfnetCheatcodesRpc>,
        program_id: &Pubkey,
    ) -> std::result::Result<(), String> {
        let payer = Keypair::new();
        client
            .context
            .svm_locker
            .airdrop(&payer.pubkey(), 1_000_000_000)
            .unwrap()
            .unwrap();
        let recent_blockhash = client
            .context
            .svm_locker
            .with_svm_reader(|svm_reader| svm_reader.latest_blockhash());
        let invoke_ix = solana_instruction::Instruction {
            program_id: *program_id,
            accounts: vec![],
            data: vec![],
        };
        let message = solana_message::Message::new_with_blockhash(
            &[invoke_ix],
            Some(&payer.pubkey()),
            &recent_blockhash,
        );
        let tx = VersionedTransaction::try_new(
            solana_message::VersionedMessage::Legacy(message),
            &[&payer],
        )
        .unwrap();
        client
            .context
            .svm_locker
            .simulate_transaction(tx, false)
            .map(|_| ())
            .map_err(|e| format!("{:?}", e.err))
    }

    fn programdata_account(
        client: &TestSetup<SurfnetCheatcodesRpc>,
        program_id: &Pubkey,
    ) -> Account {
        let programdata_address = solana_loader_v3_interface::get_program_data_address(program_id);
        client
            .context
            .svm_locker
            .get_account_local(&programdata_address)
            .inner
            .map_account()
            .unwrap()
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_set_program_authority_keeps_elf_at_programdata_offset() {
        let client = TestSetup::new(SurfnetCheatcodesRpc::empty());
        let program_id = Keypair::new().pubkey();
        let elf = crate::surfnet::noop_program::NOOP_PROGRAM_ELF;
        let metadata_size = UpgradeableLoaderState::size_of_programdata_metadata();
        let initial_authority = Pubkey::new_unique();

        client
            .rpc
            .write_program(
                Some(client.context.clone()),
                program_id.to_string(),
                hex::encode(elf),
                0,
                Some(initial_authority.to_string()),
            )
            .await
            .unwrap();
        invoke_program(&client, &program_id).unwrap();

        for new_authority in [None, Some(Pubkey::new_unique())] {
            client
                .rpc
                .set_program_authority(
                    Some(client.context.clone()),
                    program_id.to_string(),
                    new_authority.map(|a| a.to_string()),
                )
                .await
                .unwrap();

            invoke_program(&client, &program_id).unwrap_or_else(|e| {
                panic!("program not executable after authority {new_authority:?}: {e}")
            });
            let programdata = programdata_account(&client, &program_id);
            assert!(matches!(
                bincode::deserialize(&programdata.data).unwrap(),
                UpgradeableLoaderState::ProgramData { upgrade_authority_address, .. }
                    if upgrade_authority_address == new_authority
            ));
            assert_eq!(programdata.data.len(), metadata_size + elf.len());
            assert_eq!(&programdata.data[metadata_size..], elf);
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_write_program_without_authority_on_immutable_program() {
        let client = TestSetup::new(SurfnetCheatcodesRpc::empty());
        let program_id = Keypair::new().pubkey();
        let elf = crate::surfnet::noop_program::NOOP_PROGRAM_ELF;
        let metadata_size = UpgradeableLoaderState::size_of_programdata_metadata();
        let programdata_address = solana_loader_v3_interface::get_program_data_address(&program_id);

        // An immutable program as cloned from mainnet: authority None, ELF at byte 45.
        let mut programdata = vec![0u8; metadata_size + elf.len()];
        bincode::serialize_into(
            &mut programdata[..metadata_size],
            &UpgradeableLoaderState::ProgramData {
                slot: 0,
                upgrade_authority_address: None,
            },
        )
        .unwrap();
        programdata[metadata_size..].copy_from_slice(elf);
        let upgradeable = solana_sdk_ids::bpf_loader_upgradeable::id();
        set_account(
            &client,
            &programdata_address,
            &Account {
                lamports: 1_000_000_000,
                data: programdata,
                owner: upgradeable,
                executable: false,
                rent_epoch: 0,
            },
        );
        set_account(
            &client,
            &program_id,
            &Account {
                lamports: 1_000_000_000,
                data: bincode::serialize(&UpgradeableLoaderState::Program {
                    programdata_address,
                })
                .unwrap(),
                owner: upgradeable,
                executable: true,
                rent_epoch: 0,
            },
        );
        invoke_program(&client, &program_id).unwrap();

        client
            .rpc
            .write_program(
                Some(client.context.clone()),
                program_id.to_string(),
                hex::encode(elf),
                0,
                None,
            )
            .await
            .unwrap();

        let programdata = programdata_account(&client, &program_id);
        assert!(matches!(
            bincode::deserialize::<UpgradeableLoaderState>(&programdata.data).unwrap(),
            UpgradeableLoaderState::ProgramData {
                upgrade_authority_address: None,
                ..
            }
        ));
        assert_eq!(&programdata.data[metadata_size..], elf);
        invoke_program(&client, &program_id).unwrap();
    }

    #[test]
    fn test_stream_accounts_registers_multiple() {
        let client = TestSetup::new(SurfnetCheatcodesRpc::empty());

        let pubkey1 = Pubkey::new_unique();
        let pubkey2 = Pubkey::new_unique();
        let pubkey3 = Pubkey::new_unique();

        let entries = vec![
            StreamAccountsEntry {
                pubkey: pubkey1.to_string(),
                include_owned_accounts: Some(true),
            },
            StreamAccountsEntry {
                pubkey: pubkey2.to_string(),
                include_owned_accounts: Some(false),
            },
            StreamAccountsEntry {
                pubkey: pubkey3.to_string(),
                include_owned_accounts: None,
            },
        ];

        let result = client
            .rpc
            .stream_accounts(Some(client.context.clone()), entries);
        assert!(result.is_ok(), "stream_accounts should succeed");

        // Verify all accounts are registered via get_streamed_accounts
        let streamed = client
            .rpc
            .get_streamed_accounts(Some(client.context.clone()))
            .expect("Failed to get streamed accounts")
            .value;

        let accounts = serde_json::to_value(&streamed).unwrap();
        let accounts_arr = accounts["accounts"].as_array().unwrap();
        assert_eq!(accounts_arr.len(), 3, "Should have 3 streamed accounts");

        // Check individual entries
        let find = |pk: &str| {
            accounts_arr
                .iter()
                .find(|a| a["pubkey"].as_str().unwrap() == pk)
                .unwrap()
                .clone()
        };
        assert_eq!(find(&pubkey1.to_string())["includeOwnedAccounts"], true);
        assert_eq!(find(&pubkey2.to_string())["includeOwnedAccounts"], false);
        assert_eq!(find(&pubkey3.to_string())["includeOwnedAccounts"], false);
    }

    #[test]
    fn test_stream_accounts_empty_list() {
        let client = TestSetup::new(SurfnetCheatcodesRpc::empty());

        let result = client
            .rpc
            .stream_accounts(Some(client.context.clone()), vec![]);
        assert!(
            result.is_ok(),
            "stream_accounts with empty list should succeed"
        );

        let streamed = client
            .rpc
            .get_streamed_accounts(Some(client.context.clone()))
            .expect("Failed to get streamed accounts")
            .value;

        let accounts = serde_json::to_value(&streamed).unwrap();
        let accounts_arr = accounts["accounts"].as_array().unwrap();
        assert_eq!(
            accounts_arr.len(),
            0,
            "Should have no streamed accounts after empty call"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_set_account_rejects_clock_sysvar() {
        let client = TestSetup::new(SurfnetCheatcodesRpc::empty());
        let clock = || {
            client
                .context
                .svm_locker
                .with_svm_reader(|svm| svm.inner.get_sysvar::<solana_clock::Clock>())
        };
        let before = clock();
        let forged = solana_clock::Clock {
            slot: before.slot + 1_000,
            ..before.clone()
        };

        let err = client
            .rpc
            .set_account(
                Some(client.context.clone()),
                solana_sdk_ids::sysvar::clock::ID.to_string(),
                AccountUpdate {
                    data: Some(hex::encode(bincode::serialize(&forged).unwrap()).into_bytes()),
                    ..Default::default()
                },
            )
            .await
            .expect_err("setting the Clock must be rejected");

        assert_eq!(err.code, jsonrpc_core::ErrorCode::InvalidParams);
        assert_eq!(err.message, "Invalid params");
        assert_eq!(
            err.data,
            Some(serde_json::json!(format!(
                "Failed to set account {}: the Clock sysvar is maintained by surfpool; use surfnet_timeTravel instead",
                solana_sdk_ids::sysvar::clock::ID
            )))
        );
        assert_eq!(clock(), before);
    }

    #[test]
    fn test_stream_accounts_invalid_pubkey() {
        let client = TestSetup::new(SurfnetCheatcodesRpc::empty());

        let entries = vec![StreamAccountsEntry {
            pubkey: "not-a-valid-pubkey".to_string(),
            include_owned_accounts: None,
        }];

        let result = client
            .rpc
            .stream_accounts(Some(client.context.clone()), entries);
        assert!(
            result.is_err(),
            "stream_accounts with invalid pubkey should fail"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_set_token_2022_amount_preserves_extension_account_lamports() {
        use spl_token_2022_interface::{
            extension::{
                BaseStateWithExtensions, BaseStateWithExtensionsMut, ExtensionType,
                StateWithExtensions, StateWithExtensionsMut, immutable_owner::ImmutableOwner,
            },
            state::{Account as Token2022Account, AccountState},
        };

        let client = TestSetup::new(SurfnetCheatcodesRpc::empty());
        let owner = Keypair::new();
        let mint = Keypair::new();
        let token_program = spl_token_2022_interface::id();
        let associated_token_account = get_associated_token_address_with_program_id(
            &owner.pubkey(),
            &mint.pubkey(),
            &token_program,
        );

        let account_len = ExtensionType::try_calculate_account_len::<Token2022Account>(&[
            ExtensionType::ImmutableOwner,
        ])
        .unwrap();
        let mut data = vec![0; account_len];
        {
            let mut state =
                StateWithExtensionsMut::<Token2022Account>::unpack_uninitialized(&mut data)
                    .unwrap();
            state.base = Token2022Account {
                mint: mint.pubkey(),
                owner: owner.pubkey(),
                amount: 10,
                delegate: COption::None,
                state: AccountState::Initialized,
                is_native: COption::None,
                delegated_amount: 0,
                close_authority: COption::None,
            };
            state.pack_base();
            state.init_account_type().unwrap();
            state.init_extension::<ImmutableOwner>(true).unwrap();
        }

        let original_lamports = client.context.svm_locker.with_svm_reader(|svm_reader| {
            svm_reader
                .inner
                .minimum_balance_for_rent_exemption(data.len())
                + 123
        });
        set_account(
            &client,
            &mint.pubkey(),
            &Account {
                lamports: 1,
                data: vec![],
                owner: token_program,
                executable: false,
                rent_epoch: 0,
            },
        );
        set_account(
            &client,
            &associated_token_account,
            &Account {
                lamports: original_lamports,
                data,
                owner: token_program,
                executable: false,
                rent_epoch: 0,
            },
        );

        client
            .rpc
            .set_token_account(
                Some(client.context.clone()),
                owner.pubkey().to_string(),
                mint.pubkey().to_string(),
                TokenAccountUpdate {
                    amount: Some(42),
                    ..Default::default()
                },
                Some(token_program.to_string()),
            )
            .await
            .unwrap();

        let updated = client.context.svm_locker.with_svm_reader(|svm_reader| {
            svm_reader
                .inner
                .get_account(&associated_token_account)
                .unwrap()
                .unwrap()
        });
        let state = StateWithExtensions::<Token2022Account>::unpack(&updated.data).unwrap();

        assert_eq!(updated.lamports, original_lamports);
        assert_eq!(state.base.amount, 42);
        assert!(state.get_extension::<ImmutableOwner>().is_ok());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_set_native_token_2022_amount_keeps_extended_account_rent_exempt() {
        use spl_token_2022_interface::{
            extension::{
                BaseStateWithExtensions, BaseStateWithExtensionsMut, ExtensionType,
                StateWithExtensions, StateWithExtensionsMut, immutable_owner::ImmutableOwner,
            },
            state::{Account as Token2022Account, AccountState},
        };

        let client = TestSetup::new(SurfnetCheatcodesRpc::empty());
        let owner = Keypair::new();
        let mint = spl_token_interface::native_mint::id();
        let token_program = spl_token_2022_interface::id();
        let associated_token_account =
            get_associated_token_address_with_program_id(&owner.pubkey(), &mint, &token_program);

        let account_len = ExtensionType::try_calculate_account_len::<Token2022Account>(&[
            ExtensionType::ImmutableOwner,
        ])
        .unwrap();
        let extended_rent = client.context.svm_locker.with_svm_reader(|svm_reader| {
            svm_reader
                .inner
                .minimum_balance_for_rent_exemption(account_len)
        });
        let mut data = vec![0; account_len];
        {
            let mut state =
                StateWithExtensionsMut::<Token2022Account>::unpack_uninitialized(&mut data)
                    .unwrap();
            state.base = Token2022Account {
                mint,
                owner: owner.pubkey(),
                amount: 10,
                delegate: COption::None,
                state: AccountState::Initialized,
                is_native: COption::Some(extended_rent),
                delegated_amount: 0,
                close_authority: COption::None,
            };
            state.pack_base();
            state.init_account_type().unwrap();
            state.init_extension::<ImmutableOwner>(true).unwrap();
        }

        set_account(
            &client,
            &mint,
            &Account {
                lamports: 1,
                data: vec![],
                owner: token_program,
                executable: false,
                rent_epoch: 0,
            },
        );
        set_account(
            &client,
            &associated_token_account,
            &Account {
                lamports: extended_rent + 10,
                data,
                owner: token_program,
                executable: false,
                rent_epoch: 0,
            },
        );

        client
            .rpc
            .set_token_account(
                Some(client.context.clone()),
                owner.pubkey().to_string(),
                mint.to_string(),
                TokenAccountUpdate {
                    amount: Some(42),
                    ..Default::default()
                },
                Some(token_program.to_string()),
            )
            .await
            .unwrap();

        let updated = client.context.svm_locker.with_svm_reader(|svm_reader| {
            svm_reader
                .inner
                .get_account(&associated_token_account)
                .unwrap()
                .unwrap()
        });
        let state = StateWithExtensions::<Token2022Account>::unpack(&updated.data).unwrap();

        // The wrapped-SOL lamports floor tracks the extended layout, not the
        // 165-byte base.
        assert_eq!(updated.lamports, extended_rent + 42);
        assert_eq!(state.base.amount, 42);
        assert_eq!(state.base.is_native, COption::Some(extended_rent));
        assert!(state.get_extension::<ImmutableOwner>().is_ok());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_set_token_2022_native_mint_amount_is_backed_by_lamports() {
        use spl_token_2022_interface::{
            extension::StateWithExtensions,
            instruction::close_account,
            state::{Account as Token2022Account, Mint as Token2022Mint},
        };

        let client = TestSetup::new(SurfnetCheatcodesRpc::empty());
        let owner = Keypair::new();
        let recipient = Pubkey::new_unique();
        let mint = spl_token_2022_interface::native_mint::id();
        let token_program = spl_token_2022_interface::id();
        let wrapped = 1_000_000_000;

        let mut mint_data = vec![0; Token2022Mint::LEN];
        Token2022Mint {
            decimals: spl_token_2022_interface::native_mint::DECIMALS,
            is_initialized: true,
            ..Default::default()
        }
        .pack_into_slice(&mut mint_data);
        let mint_rent = client.context.svm_locker.with_svm_reader(|svm| {
            svm.inner
                .minimum_balance_for_rent_exemption(mint_data.len())
        });
        set_account(
            &client,
            &mint,
            &Account {
                lamports: mint_rent,
                data: mint_data,
                owner: token_program,
                executable: false,
                rent_epoch: 0,
            },
        );
        client
            .context
            .svm_locker
            .airdrop(&owner.pubkey(), 1_000_000_000)
            .unwrap()
            .unwrap();

        client
            .rpc
            .set_token_account(
                Some(client.context.clone()),
                owner.pubkey().to_string(),
                mint.to_string(),
                TokenAccountUpdate {
                    amount: Some(wrapped),
                    ..Default::default()
                },
                Some(token_program.to_string()),
            )
            .await
            .unwrap();

        let ata =
            get_associated_token_address_with_program_id(&owner.pubkey(), &mint, &token_program);
        let account = client
            .context
            .svm_locker
            .with_svm_reader(|svm| svm.inner.get_account(&ata).unwrap().unwrap());
        let state = StateWithExtensions::<Token2022Account>::unpack(&account.data).unwrap();
        let rent = client.context.svm_locker.with_svm_reader(|svm| {
            svm.inner
                .minimum_balance_for_rent_exemption(account.data.len())
        });
        assert_eq!(state.base.amount, wrapped);
        assert_eq!(state.base.is_native, COption::Some(rent));
        assert_eq!(account.lamports, rent + wrapped);

        let instruction = close_account(
            &token_program,
            &ata,
            &recipient,
            &owner.pubkey(),
            &[&owner.pubkey()],
        )
        .unwrap();
        let blockhash = client
            .context
            .svm_locker
            .with_svm_reader(|svm| svm.latest_blockhash());
        let transaction = Transaction::new_signed_with_payer(
            &[instruction],
            Some(&owner.pubkey()),
            &[&owner],
            blockhash,
        );
        let close_result = client
            .context
            .svm_locker
            .with_svm_writer(|svm| svm.send_transaction(transaction.into(), false, false));
        assert!(
            close_result.is_ok(),
            "a funded Token-2022 wrapped SOL ATA should unwrap: {close_result:?}"
        );
        let received = client
            .context
            .svm_locker
            .with_svm_reader(|svm| svm.inner.get_account(&recipient).unwrap().unwrap().lamports);
        assert_eq!(received, rent + wrapped);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_set_token_2022_native_mint_update_rejects_lamport_overflow() {
        use spl_token_2022_interface::{
            extension::StateWithExtensions,
            state::{Account as Token2022Account, Mint as Token2022Mint},
        };

        let client = TestSetup::new(SurfnetCheatcodesRpc::empty());
        let owner = Pubkey::new_unique();
        let mint = spl_token_2022_interface::native_mint::id();
        let token_program = spl_token_2022_interface::id();
        let wrapped = 1_000_000_000;

        let mut mint_data = vec![0; Token2022Mint::LEN];
        Token2022Mint {
            decimals: spl_token_2022_interface::native_mint::DECIMALS,
            is_initialized: true,
            ..Default::default()
        }
        .pack_into_slice(&mut mint_data);
        let mint_rent = client.context.svm_locker.with_svm_reader(|svm| {
            svm.inner
                .minimum_balance_for_rent_exemption(mint_data.len())
        });
        set_account(
            &client,
            &mint,
            &Account {
                lamports: mint_rent,
                data: mint_data,
                owner: token_program,
                executable: false,
                rent_epoch: 0,
            },
        );

        let set_amount = |amount| {
            client.rpc.set_token_account(
                Some(client.context.clone()),
                owner.to_string(),
                mint.to_string(),
                TokenAccountUpdate {
                    amount: Some(amount),
                    ..Default::default()
                },
                Some(token_program.to_string()),
            )
        };
        set_amount(wrapped).await.unwrap();
        let err = set_amount(u64::MAX)
            .await
            .expect_err("an amount that overflows lamports must be rejected");
        assert!(
            err.to_string()
                .contains("Native token balance overflows lamports"),
            "unexpected error: {err}"
        );

        let ata = get_associated_token_address_with_program_id(&owner, &mint, &token_program);
        let account = client
            .context
            .svm_locker
            .with_svm_reader(|svm| svm.inner.get_account(&ata).unwrap().unwrap());
        let state = StateWithExtensions::<Token2022Account>::unpack(&account.data).unwrap();
        let rent = client.context.svm_locker.with_svm_reader(|svm| {
            svm.inner
                .minimum_balance_for_rent_exemption(account.data.len())
        });
        assert_eq!(state.base.amount, wrapped);
        assert_eq!(account.lamports, rent + wrapped);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_set_token_2022_fee_mint_supports_real_transfer() {
        use spl_token_2022_interface::{
            extension::{
                BaseStateWithExtensionsMut, ExtensionType, StateWithExtensionsMut,
                transfer_fee::TransferFeeConfig,
            },
            state::Mint as Token2022Mint,
        };

        let client = TestSetup::new(SurfnetCheatcodesRpc::empty());
        let source_owner = Keypair::new();
        let destination_owner = Keypair::new();
        let mint = Pubkey::new_unique();
        let token_program = spl_token_2022_interface::id();
        let mint_len = ExtensionType::try_calculate_account_len::<Token2022Mint>(&[
            ExtensionType::TransferFeeConfig,
        ])
        .unwrap();
        let mut mint_data = vec![0; mint_len];
        {
            let mut state =
                StateWithExtensionsMut::<Token2022Mint>::unpack_uninitialized(&mut mint_data)
                    .unwrap();
            let config = state.init_extension::<TransferFeeConfig>(true).unwrap();
            for fee in [
                &mut config.older_transfer_fee,
                &mut config.newer_transfer_fee,
            ] {
                fee.transfer_fee_basis_points = 100.into();
                fee.maximum_fee = 100.into();
            }
            state.base = Token2022Mint {
                supply: 500,
                decimals: 0,
                is_initialized: true,
                ..Default::default()
            };
            state.pack_base();
            state.init_account_type().unwrap();
        }
        let mint_rent = client.context.svm_locker.with_svm_reader(|svm| {
            svm.inner
                .minimum_balance_for_rent_exemption(mint_data.len())
        });
        set_account(
            &client,
            &mint,
            &Account {
                lamports: mint_rent,
                data: mint_data,
                owner: token_program,
                executable: false,
                rent_epoch: 0,
            },
        );
        client
            .context
            .svm_locker
            .airdrop(&source_owner.pubkey(), 1_000_000_000)
            .unwrap()
            .unwrap();

        for (owner, amount) in [(&source_owner, 500), (&destination_owner, 0)] {
            client
                .rpc
                .set_token_account(
                    Some(client.context.clone()),
                    owner.pubkey().to_string(),
                    mint.to_string(),
                    TokenAccountUpdate {
                        amount: Some(amount),
                        ..Default::default()
                    },
                    Some(token_program.to_string()),
                )
                .await
                .unwrap();
        }

        let source_ata = get_associated_token_address_with_program_id(
            &source_owner.pubkey(),
            &mint,
            &token_program,
        );
        let destination_ata = get_associated_token_address_with_program_id(
            &destination_owner.pubkey(),
            &mint,
            &token_program,
        );
        let instruction = transfer_checked(
            &token_program,
            &source_ata,
            &mint,
            &destination_ata,
            &source_owner.pubkey(),
            &[&source_owner.pubkey()],
            100,
            0,
        )
        .unwrap();
        let blockhash = client
            .context
            .svm_locker
            .with_svm_reader(|svm| svm.latest_blockhash());
        let transaction = Transaction::new_signed_with_payer(
            &[instruction],
            Some(&source_owner.pubkey()),
            &[&source_owner],
            blockhash,
        );
        let transfer_result = client
            .context
            .svm_locker
            .with_svm_writer(|svm| svm.send_transaction(transaction.into(), false, false));
        assert!(
            transfer_result.is_ok(),
            "a funded Token-2022 transfer-fee ATA should support a real transfer: {transfer_result:?}"
        );
        client.context.svm_locker.with_svm_reader(|svm| {
            use spl_token_2022_interface::{
                extension::{
                    BaseStateWithExtensions, StateWithExtensions, immutable_owner::ImmutableOwner,
                    transfer_fee::TransferFeeAmount,
                },
                state::Account as Token2022Account,
            };
            for (address, expected_amount) in [(source_ata, 400), (destination_ata, 99)] {
                let account = svm.get_account(&address).unwrap().unwrap();
                let state = StateWithExtensions::<Token2022Account>::unpack(&account.data).unwrap();
                assert_eq!(state.base.amount, expected_amount);
                assert!(state.get_extension::<ImmutableOwner>().is_ok());
                assert!(
                    account.lamports
                        >= svm
                            .inner
                            .minimum_balance_for_rent_exemption(account.data.len())
                );
                let fee = state.get_extension::<TransferFeeAmount>().unwrap();
                assert_eq!(
                    u64::from(fee.withheld_amount),
                    if address == destination_ata { 1 } else { 0 }
                );
            }
        });
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_set_token_2022_ata_preserves_immutable_owner_rule() {
        use spl_token_2022_interface::instruction::{AuthorityType, set_authority};

        let client = TestSetup::new(SurfnetCheatcodesRpc::empty());
        let owner = Keypair::new();
        let new_owner = Pubkey::new_unique();
        let mint = Pubkey::new_unique();
        let token_program = spl_token_2022_interface::id();
        let mut mint_data = [0u8; spl_token_2022_interface::state::Mint::LEN];
        spl_token_2022_interface::state::Mint {
            decimals: 0,
            is_initialized: true,
            ..Default::default()
        }
        .pack_into_slice(&mut mint_data);
        set_account(
            &client,
            &mint,
            &Account {
                lamports: 1_461_600,
                data: mint_data.to_vec(),
                owner: token_program,
                executable: false,
                rent_epoch: 0,
            },
        );
        client
            .context
            .svm_locker
            .airdrop(&owner.pubkey(), 1_000_000_000)
            .unwrap()
            .unwrap();
        client
            .rpc
            .set_token_account(
                Some(client.context.clone()),
                owner.pubkey().to_string(),
                mint.to_string(),
                TokenAccountUpdate {
                    amount: Some(100),
                    ..Default::default()
                },
                Some(token_program.to_string()),
            )
            .await
            .unwrap();

        let ata =
            get_associated_token_address_with_program_id(&owner.pubkey(), &mint, &token_program);
        let instruction = set_authority(
            &token_program,
            &ata,
            Some(&new_owner),
            AuthorityType::AccountOwner,
            &owner.pubkey(),
            &[],
        )
        .unwrap();
        let blockhash = client
            .context
            .svm_locker
            .with_svm_reader(|svm| svm.latest_blockhash());
        let transaction = Transaction::new_signed_with_payer(
            &[instruction],
            Some(&owner.pubkey()),
            &[&owner],
            blockhash,
        );
        let change_owner_result = client
            .context
            .svm_locker
            .with_svm_writer(|svm| svm.send_transaction(transaction.into(), false, false));
        assert_eq!(
            change_owner_result
                .expect_err("a Token-2022 ATA must reject owner changes")
                .err,
            solana_transaction_error::TransactionError::InstructionError(
                0,
                solana_instruction::error::InstructionError::Custom(
                    spl_token_2022_interface::error::TokenError::ImmutableOwner as u32,
                ),
            )
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_set_confidential_token_account_spendable() {
        use bytemuck::bytes_of;
        use solana_zk_sdk::encryption::{
            auth_encryption::{AeCiphertext, AeKey},
            elgamal::ElGamalKeypair,
        };
        use solana_zk_sdk_pod::encryption::elgamal::PodElGamalPubkey;
        use spl_token_2022_interface::extension::{
            BaseStateWithExtensions, StateWithExtensions,
            confidential_transfer::ConfidentialTransferAccount,
        };
        use surfpool_types::types::ConfidentialTransferAccountUpdate;

        let client = TestSetup::new(SurfnetCheatcodesRpc::empty());
        let owner = Keypair::new();
        let mint = Keypair::new();
        let token_program = spl_token_2022_interface::id();

        // Owner's confidential keys (in practice derived from the wallet signer).
        let elgamal = ElGamalKeypair::new_rand();
        let elgamal_pubkey_pod = PodElGamalPubkey::from(elgamal.pubkey_owned());
        let elgamal_b58 = bs58::encode(bytes_of(&elgamal_pubkey_pod)).into_string();
        let ae_bytes = [7u8; 16];
        let ae_b58 = bs58::encode(ae_bytes).into_string();
        let amount = 5_000u64;

        let update = TokenAccountUpdate {
            confidential: Some(ConfidentialTransferAccountUpdate {
                elgamal_pubkey: elgamal_b58,
                aes_key: Some(ae_b58),
                amount: Some(amount),
                approved: Some(true),
                ..Default::default()
            }),
            ..Default::default()
        };

        let result = client
            .rpc
            .set_token_account(
                Some(client.context.clone()),
                owner.pubkey().to_string(),
                mint.pubkey().to_string(),
                update,
                Some(token_program.to_string()),
            )
            .await;
        assert!(
            result.is_ok(),
            "set_token_account failed: {:?}",
            result.err()
        );

        let ata = get_associated_token_address_with_program_id(
            &owner.pubkey(),
            &mint.pubkey(),
            &token_program,
        );
        let account = client
            .context
            .svm_locker
            .with_svm_reader(|svm_reader| svm_reader.inner.get_account(&ata).unwrap().unwrap());

        let state =
            StateWithExtensions::<spl_token_2022_interface::state::Account>::unpack(&account.data)
                .expect("account should unpack with extensions");
        let ext = state
            .get_extension::<ConfidentialTransferAccount>()
            .expect("confidential extension should be present");

        assert!(bool::from(ext.approved), "account should be approved");
        assert_eq!(
            ext.elgamal_pubkey, elgamal_pubkey_pod,
            "stored ElGamal pubkey should match"
        );

        // The owner can decrypt the balance with its AES key.
        let ae_key = AeKey::from(ae_bytes);
        let ae_ct = AeCiphertext::try_from(ext.decryptable_available_balance)
            .expect("decryptable balance should decode");
        assert_eq!(
            ae_key.decrypt(&ae_ct),
            Some(amount),
            "decryptable available balance should decrypt to the requested amount"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_set_confidential_token_account_requires_aes_key() {
        use bytemuck::bytes_of;
        use solana_zk_sdk::encryption::elgamal::ElGamalKeypair;
        use solana_zk_sdk_pod::encryption::elgamal::PodElGamalPubkey;
        use surfpool_types::types::ConfidentialTransferAccountUpdate;

        let client = TestSetup::new(SurfnetCheatcodesRpc::empty());
        let owner = Keypair::new();
        let mint = Keypair::new();

        let elgamal = ElGamalKeypair::new_rand();
        let elgamal_b58 =
            bs58::encode(bytes_of(&PodElGamalPubkey::from(elgamal.pubkey_owned()))).into_string();

        // No aesKey — even a zero-balance (receive-only) account needs one to
        // produce a valid owner-decryptable `encrypt(0)`, so this must fail
        // rather than write a placeholder ciphertext.
        let update = TokenAccountUpdate {
            confidential: Some(ConfidentialTransferAccountUpdate {
                elgamal_pubkey: elgamal_b58,
                aes_key: None,
                amount: None,
                ..Default::default()
            }),
            ..Default::default()
        };

        let result = client
            .rpc
            .set_token_account(
                Some(client.context.clone()),
                owner.pubkey().to_string(),
                mint.pubkey().to_string(),
                update,
                Some(spl_token_2022_interface::id().to_string()),
            )
            .await;
        assert!(
            result.is_err(),
            "confidential account without aesKey should fail"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_set_confidential_token_account_zero_balance_decrypts_to_zero() {
        use bytemuck::bytes_of;
        use solana_zk_sdk::encryption::{
            auth_encryption::{AeCiphertext, AeKey},
            elgamal::ElGamalKeypair,
        };
        use solana_zk_sdk_pod::encryption::elgamal::PodElGamalPubkey;
        use spl_token_2022_interface::extension::{
            BaseStateWithExtensions, StateWithExtensions,
            confidential_transfer::ConfidentialTransferAccount,
        };
        use surfpool_types::types::ConfidentialTransferAccountUpdate;

        let client = TestSetup::new(SurfnetCheatcodesRpc::empty());
        let owner = Keypair::new();
        let mint = Keypair::new();
        let token_program = spl_token_2022_interface::id();

        let elgamal = ElGamalKeypair::new_rand();
        let elgamal_b58 =
            bs58::encode(bytes_of(&PodElGamalPubkey::from(elgamal.pubkey_owned()))).into_string();
        let ae_bytes = [9u8; 16];
        let ae_b58 = bs58::encode(ae_bytes).into_string();

        // Receive-only account: amount 0, but with aesKey it must store a real
        // encrypt(0) the owner can decrypt (not an all-zero placeholder).
        let update = TokenAccountUpdate {
            confidential: Some(ConfidentialTransferAccountUpdate {
                elgamal_pubkey: elgamal_b58,
                aes_key: Some(ae_b58),
                amount: None,
                ..Default::default()
            }),
            ..Default::default()
        };

        let result = client
            .rpc
            .set_token_account(
                Some(client.context.clone()),
                owner.pubkey().to_string(),
                mint.pubkey().to_string(),
                update,
                Some(token_program.to_string()),
            )
            .await;
        assert!(result.is_ok(), "setup failed: {:?}", result.err());

        let ata = get_associated_token_address_with_program_id(
            &owner.pubkey(),
            &mint.pubkey(),
            &token_program,
        );
        let account = client
            .context
            .svm_locker
            .with_svm_reader(|svm_reader| svm_reader.inner.get_account(&ata).unwrap().unwrap());
        let state =
            StateWithExtensions::<spl_token_2022_interface::state::Account>::unpack(&account.data)
                .expect("account should unpack with extensions");
        let ext = state
            .get_extension::<ConfidentialTransferAccount>()
            .expect("confidential extension should be present");

        let ae_key = AeKey::from(ae_bytes);
        let ae_ct = AeCiphertext::try_from(ext.decryptable_available_balance)
            .expect("decryptable balance should be a valid AES ciphertext");
        assert_eq!(
            ae_key.decrypt(&ae_ct),
            Some(0),
            "receive-only account's decryptable balance should decrypt to 0"
        );
    }

    /// The whole point of the pair: derive keys, set a confidential balance, read it
    /// back. The only thing the test computes locally is the two ed25519 signatures a
    /// wallet would produce; the ElGamal and AES keys are derived by
    /// `surfnet_deriveConfidentialKeys`, and the balance is encrypted by
    /// `surfnet_setTokenAccount` and decrypted by `surfnet_getConfidentialBalance`.
    #[tokio::test(flavor = "multi_thread")]
    async fn test_confidential_balance_round_trip() {
        use surfpool_types::types::ConfidentialTransferAccountUpdate;

        let client = TestSetup::new(SurfnetCheatcodesRpc::empty());
        let owner = Keypair::new();
        let mint = Keypair::new();
        let token_program = spl_token_2022_interface::id();
        let token_account = get_associated_token_address_with_program_id(
            &owner.pubkey(),
            &mint.pubkey(),
            &token_program,
        );

        let signature = confidential_key_signature(&owner, &token_account);
        let keys = client
            .rpc
            .derive_confidential_keys(Some(client.context.clone()), signature)
            .expect("key derivation should succeed")
            .value;

        client
            .rpc
            .set_token_account(
                Some(client.context.clone()),
                owner.pubkey().to_string(),
                mint.pubkey().to_string(),
                TokenAccountUpdate {
                    confidential: Some(ConfidentialTransferAccountUpdate {
                        elgamal_pubkey: keys.elgamal_pubkey.clone(),
                        aes_key: Some(keys.aes_key.clone()),
                        amount: Some(10),
                        ..Default::default()
                    }),
                    ..Default::default()
                },
                Some(token_program.to_string()),
            )
            .await
            .expect("set_token_account should succeed");

        let result = client
            .rpc
            .get_confidential_balance(
                Some(client.context.clone()),
                token_account.to_string(),
                ConfidentialBalanceKeys {
                    aes_key: Some(keys.aes_key),
                    elgamal_secret_key: Some(keys.elgamal_secret_key),
                },
            )
            .await
            .expect("get_confidential_balance should succeed")
            .value;

        let balance = result.available.expect("available balance should decrypt");
        assert_eq!(balance, 10);
        // Shape check, not a decryption check: the setter writes an all-zero pending
        // ciphertext, which is the identity point and decodes to 0 under any key. The
        // decrypt path is covered by test_confidential_pending_balance_recombines_lo_and_hi.
        assert_eq!(
            result.pending,
            Some(0),
            "pending should be present when an elgamalSecretKey is supplied"
        );
        assert_eq!(result.pending_balance_credit_counter, 0);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_set_mint_writes_confidential_transfer_extension() {
        use bytemuck::bytes_of;
        use solana_zk_sdk::encryption::elgamal::ElGamalKeypair;
        use solana_zk_sdk_pod::encryption::elgamal::PodElGamalPubkey;
        use spl_token_2022_interface::extension::{
            BaseStateWithExtensions, StateWithExtensions,
            confidential_transfer::ConfidentialTransferMint,
        };
        use surfpool_types::types::ConfidentialTransferMintUpdate;

        let client = TestSetup::new(SurfnetCheatcodesRpc::empty());
        let mint = Keypair::new();
        let authority = Keypair::new();
        let auditor = PodElGamalPubkey::from(ElGamalKeypair::new_rand().pubkey_owned());

        client
            .rpc
            .set_mint(
                Some(client.context.clone()),
                mint.pubkey().to_string(),
                MintUpdate {
                    decimals: Some(6),
                    confidential: Some(ConfidentialTransferMintUpdate {
                        authority: Some(Some(authority.pubkey().to_string())),
                        auditor_elgamal_pubkey: Some(Some(
                            bs58::encode(bytes_of(&auditor)).into_string(),
                        )),
                        ..Default::default()
                    }),
                    ..Default::default()
                },
                Some(spl_token_2022_interface::id().to_string()),
            )
            .await
            .expect("set_mint should succeed");

        let account = client.context.svm_locker.with_svm_reader(|svm_reader| {
            svm_reader
                .inner
                .get_account(&mint.pubkey())
                .unwrap()
                .unwrap()
        });
        assert_eq!(account.owner, spl_token_2022_interface::id());

        let state =
            StateWithExtensions::<spl_token_2022_interface::state::Mint>::unpack(&account.data)
                .expect("mint should unpack with extensions");
        let ext = state
            .get_extension::<ConfidentialTransferMint>()
            .expect("confidential mint extension should be present");

        assert_eq!(state.base.decimals, 6);
        assert_eq!(bytes_of(&ext.authority), authority.pubkey().as_ref());
        assert_eq!(bytes_of(&ext.auditor_elgamal_pubkey), bytes_of(&auditor));
        assert!(
            bool::from(ext.auto_approve_new_accounts),
            "new accounts should be auto-approved by default"
        );

        for token_program in [None, Some(spl_token_interface::id().to_string())] {
            let mint = Keypair::new();
            let error = client
                .rpc
                .set_mint(
                    Some(client.context.clone()),
                    mint.pubkey().to_string(),
                    MintUpdate {
                        confidential: Some(ConfidentialTransferMintUpdate::default()),
                        ..Default::default()
                    },
                    token_program,
                )
                .await
                .expect_err("a confidential mint outside Token-2022 should be refused");
            assert_eq!(error.code, jsonrpc_core::ErrorCode::InvalidParams);

            let account = client.context.svm_locker.with_svm_reader(|svm_reader| {
                svm_reader.inner.get_account(&mint.pubkey()).unwrap()
            });
            assert!(account.is_none(), "the refused mint should not be written");
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_set_mint_writes_plain_spl_token_mint() {
        let client = TestSetup::new(SurfnetCheatcodesRpc::empty());
        let mint = Keypair::new();
        let mint_authority = Keypair::new();

        client
            .rpc
            .set_mint(
                Some(client.context.clone()),
                mint.pubkey().to_string(),
                MintUpdate {
                    decimals: Some(9),
                    mint_authority: Some(SetSomeAccount::Account(
                        mint_authority.pubkey().to_string(),
                    )),
                    supply: Some(1_000),
                    confidential: None,
                },
                None,
            )
            .await
            .expect("set_mint should succeed");

        let account = client.context.svm_locker.with_svm_reader(|svm_reader| {
            svm_reader
                .inner
                .get_account(&mint.pubkey())
                .unwrap()
                .unwrap()
        });
        assert_eq!(account.owner, spl_token_interface::id());
        assert_eq!(account.data.len(), Mint::LEN);

        let (decimals, supply, authority) = match MintAccount::unpack(&account.data)
            .expect("mint should unpack")
        {
            MintAccount::SplToken2022(base) => (base.decimals, base.supply, base.mint_authority),
            MintAccount::SplToken(base) => (base.decimals, base.supply, base.mint_authority),
        };
        assert_eq!(decimals, 9);
        assert_eq!(supply, 1_000);
        assert_eq!(authority, COption::Some(mint_authority.pubkey()));
    }

    const TRANSFER_FEE_MINT_LAMPORTS: u64 = 10_000_000_000;

    /// Seeds a Token-2022 mint carrying a transfer-fee config and more lamports
    /// than its rent floor, and returns its data length.
    fn set_transfer_fee_mint(client: &TestSetup<SurfnetCheatcodesRpc>, mint: &Pubkey) -> usize {
        use spl_token_2022_interface::extension::{
            BaseStateWithExtensionsMut, ExtensionType, StateWithExtensionsMut,
            transfer_fee::TransferFeeConfig,
        };

        let mint_len = ExtensionType::try_calculate_account_len::<
            spl_token_2022_interface::state::Mint,
        >(&[ExtensionType::TransferFeeConfig])
        .unwrap();
        let mut data = vec![0u8; mint_len];
        let mut state =
            StateWithExtensionsMut::<spl_token_2022_interface::state::Mint>::unpack_uninitialized(
                &mut data,
            )
            .expect("mint buffer should initialize");
        state.base = spl_token_2022_interface::state::Mint {
            decimals: 2,
            is_initialized: true,
            ..Default::default()
        };
        state.pack_base();
        state.init_account_type().unwrap();
        state.init_extension::<TransferFeeConfig>(false).unwrap();

        set_account(
            client,
            mint,
            &Account {
                lamports: TRANSFER_FEE_MINT_LAMPORTS,
                data,
                owner: spl_token_2022_interface::id(),
                executable: false,
                rent_epoch: 0,
            },
        );
        mint_len
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_set_mint_preserves_existing_extensions() {
        let client = TestSetup::new(SurfnetCheatcodesRpc::empty());
        let mint = Keypair::new();
        let mint_len = set_transfer_fee_mint(&client, &mint.pubkey());

        client
            .rpc
            .set_mint(
                Some(client.context.clone()),
                mint.pubkey().to_string(),
                MintUpdate {
                    decimals: Some(4),
                    ..Default::default()
                },
                Some(spl_token_2022_interface::id().to_string()),
            )
            .await
            .expect("set_mint should succeed");

        let account = client.context.svm_locker.with_svm_reader(|svm_reader| {
            svm_reader
                .inner
                .get_account(&mint.pubkey())
                .unwrap()
                .unwrap()
        });
        assert_eq!(account.data.len(), mint_len);
        assert_eq!(account.lamports, TRANSFER_FEE_MINT_LAMPORTS);
        assert_eq!(MintAccount::unpack(&account.data).unwrap().decimals(), 4);
        assert!(
            mint_has_transfer_fee_config(&account.data),
            "patching the base must leave the extension tail intact"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_set_mint_merges_partial_confidential_update() {
        use bytemuck::bytes_of;
        use solana_zk_sdk::encryption::elgamal::ElGamalKeypair;
        use solana_zk_sdk_pod::encryption::elgamal::PodElGamalPubkey;
        use spl_token_2022_interface::extension::{
            BaseStateWithExtensions, StateWithExtensions,
            confidential_transfer::ConfidentialTransferMint,
        };
        use surfpool_types::types::ConfidentialTransferMintUpdate;

        let client = TestSetup::new(SurfnetCheatcodesRpc::empty());
        let mint = Keypair::new();
        let new_authority = Keypair::new();
        let auditor = PodElGamalPubkey::from(ElGamalKeypair::new_rand().pubkey_owned());
        set_transfer_fee_mint(&client, &mint.pubkey());

        for confidential in [
            ConfidentialTransferMintUpdate {
                authority: Some(Some(Keypair::new().pubkey().to_string())),
                auditor_elgamal_pubkey: Some(Some(bs58::encode(bytes_of(&auditor)).into_string())),
                auto_approve_new_accounts: Some(false),
            },
            ConfidentialTransferMintUpdate {
                authority: Some(Some(new_authority.pubkey().to_string())),
                ..Default::default()
            },
        ] {
            client
                .rpc
                .set_mint(
                    Some(client.context.clone()),
                    mint.pubkey().to_string(),
                    MintUpdate {
                        confidential: Some(confidential),
                        ..Default::default()
                    },
                    Some(spl_token_2022_interface::id().to_string()),
                )
                .await
                .expect("set_mint should succeed");
        }

        let account = client.context.svm_locker.with_svm_reader(|svm_reader| {
            svm_reader
                .inner
                .get_account(&mint.pubkey())
                .unwrap()
                .unwrap()
        });
        let state =
            StateWithExtensions::<spl_token_2022_interface::state::Mint>::unpack(&account.data)
                .expect("mint should unpack with extensions");
        let ext = state
            .get_extension::<ConfidentialTransferMint>()
            .expect("confidential mint extension should be present");
        assert_eq!(bytes_of(&ext.authority), new_authority.pubkey().as_ref());
        assert_eq!(bytes_of(&ext.auditor_elgamal_pubkey), bytes_of(&auditor));
        assert!(!bool::from(ext.auto_approve_new_accounts));
        assert!(mint_has_transfer_fee_config(&account.data));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_set_mint_null_clears_confidential_authority_and_auditor() {
        use bytemuck::bytes_of;
        use solana_zk_sdk::encryption::elgamal::ElGamalKeypair;
        use solana_zk_sdk_pod::encryption::elgamal::PodElGamalPubkey;
        use spl_token_2022_interface::extension::{
            BaseStateWithExtensions, StateWithExtensions,
            confidential_transfer::ConfidentialTransferMint,
        };

        let client = TestSetup::new(SurfnetCheatcodesRpc::empty());
        let mint = Keypair::new();
        let auditor = PodElGamalPubkey::from(ElGamalKeypair::new_rand().pubkey_owned());

        for confidential in [
            serde_json::json!({
                "authority": Keypair::new().pubkey().to_string(),
                "auditorElgamalPubkey": bs58::encode(bytes_of(&auditor)).into_string(),
            }),
            serde_json::json!({ "authority": null, "auditorElgamalPubkey": null }),
        ] {
            client
                .rpc
                .set_mint(
                    Some(client.context.clone()),
                    mint.pubkey().to_string(),
                    serde_json::from_value(serde_json::json!({ "confidential": confidential }))
                        .unwrap(),
                    Some(spl_token_2022_interface::id().to_string()),
                )
                .await
                .expect("set_mint should succeed");
        }

        let account = client.context.svm_locker.with_svm_reader(|svm_reader| {
            svm_reader
                .inner
                .get_account(&mint.pubkey())
                .unwrap()
                .unwrap()
        });
        let state =
            StateWithExtensions::<spl_token_2022_interface::state::Mint>::unpack(&account.data)
                .expect("mint should unpack with extensions");
        let ext = state
            .get_extension::<ConfidentialTransferMint>()
            .expect("confidential mint extension should be present");
        assert_eq!(bytes_of(&ext.authority), &[0u8; 32]);
        assert_eq!(bytes_of(&ext.auditor_elgamal_pubkey), &[0u8; 32]);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_set_mint_resolves_token_program_from_the_mint_owner() {
        use spl_token_2022_interface::extension::{
            BaseStateWithExtensions, StateWithExtensions,
            confidential_transfer::ConfidentialTransferMint,
        };
        use surfpool_types::types::ConfidentialTransferMintUpdate;

        let client = TestSetup::new(SurfnetCheatcodesRpc::empty());
        let mint = Keypair::new();
        let data = MintAccount::new(&spl_token_interface::id()).pack_into_vec();
        set_account(
            &client,
            &mint.pubkey(),
            &Account {
                lamports: TRANSFER_FEE_MINT_LAMPORTS,
                data: data.clone(),
                owner: Pubkey::new_unique(),
                executable: false,
                rent_epoch: 0,
            },
        );

        let error = client
            .rpc
            .set_mint(
                Some(client.context.clone()),
                mint.pubkey().to_string(),
                MintUpdate {
                    decimals: Some(4),
                    ..Default::default()
                },
                None,
            )
            .await
            .expect_err("a mint owned by neither token program should be refused");
        assert_eq!(error.code, jsonrpc_core::ErrorCode::InvalidParams);

        let account = client.context.svm_locker.with_svm_reader(|svm_reader| {
            svm_reader
                .inner
                .get_account(&mint.pubkey())
                .unwrap()
                .unwrap()
        });
        assert_eq!(account.data, data);

        let mint = Keypair::new();
        set_transfer_fee_mint(&client, &mint.pubkey());

        let error = client
            .rpc
            .set_mint(
                Some(client.context.clone()),
                mint.pubkey().to_string(),
                MintUpdate {
                    decimals: Some(4),
                    ..Default::default()
                },
                Some(spl_token_interface::id().to_string()),
            )
            .await
            .expect_err("a token program other than the mint's owner should be refused");
        assert_eq!(error.code, jsonrpc_core::ErrorCode::InvalidParams);
        assert!(error.message.contains("owned by"), "got: {}", error.message);

        let account = client.context.svm_locker.with_svm_reader(|svm_reader| {
            svm_reader
                .inner
                .get_account(&mint.pubkey())
                .unwrap()
                .unwrap()
        });
        assert_eq!(MintAccount::unpack(&account.data).unwrap().decimals(), 2);

        client
            .rpc
            .set_mint(
                Some(client.context.clone()),
                mint.pubkey().to_string(),
                MintUpdate {
                    confidential: Some(ConfidentialTransferMintUpdate::default()),
                    ..Default::default()
                },
                None,
            )
            .await
            .expect("an omitted token program should resolve to the mint's owner");

        let account = client.context.svm_locker.with_svm_reader(|svm_reader| {
            svm_reader
                .inner
                .get_account(&mint.pubkey())
                .unwrap()
                .unwrap()
        });
        assert_eq!(account.owner, spl_token_2022_interface::id());
        let state =
            StateWithExtensions::<spl_token_2022_interface::state::Mint>::unpack(&account.data)
                .expect("mint should unpack with extensions");
        assert!(state.get_extension::<ConfidentialTransferMint>().is_ok());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_confidential_mint_feeds_set_token_account() {
        use bytemuck::bytes_of;
        use solana_zk_sdk::encryption::elgamal::ElGamalKeypair;
        use solana_zk_sdk_pod::encryption::elgamal::PodElGamalPubkey;
        use surfpool_types::types::{
            ConfidentialTransferAccountUpdate, ConfidentialTransferMintUpdate,
        };

        let client = TestSetup::new(SurfnetCheatcodesRpc::empty());
        let owner = Keypair::new();
        let mint = Keypair::new();
        let token_program = spl_token_2022_interface::id();
        let auditor = PodElGamalPubkey::from(ElGamalKeypair::new_rand().pubkey_owned());

        client
            .rpc
            .set_mint(
                Some(client.context.clone()),
                mint.pubkey().to_string(),
                MintUpdate {
                    decimals: Some(6),
                    confidential: Some(ConfidentialTransferMintUpdate {
                        auditor_elgamal_pubkey: Some(Some(
                            bs58::encode(bytes_of(&auditor)).into_string(),
                        )),
                        ..Default::default()
                    }),
                    ..Default::default()
                },
                Some(token_program.to_string()),
            )
            .await
            .expect("set_mint should succeed");

        let token_account = get_associated_token_address_with_program_id(
            &owner.pubkey(),
            &mint.pubkey(),
            &token_program,
        );
        let keys = client
            .rpc
            .derive_confidential_keys(
                Some(client.context.clone()),
                confidential_key_signature(&owner, &token_account),
            )
            .expect("key derivation should succeed")
            .value;

        client
            .rpc
            .set_token_account(
                Some(client.context.clone()),
                owner.pubkey().to_string(),
                mint.pubkey().to_string(),
                TokenAccountUpdate {
                    confidential: Some(ConfidentialTransferAccountUpdate {
                        elgamal_pubkey: keys.elgamal_pubkey.clone(),
                        aes_key: Some(keys.aes_key.clone()),
                        amount: Some(4_200),
                        ..Default::default()
                    }),
                    ..Default::default()
                },
                Some(token_program.to_string()),
            )
            .await
            .expect("set_token_account should succeed");

        let balance = client
            .rpc
            .get_confidential_balance(
                Some(client.context.clone()),
                token_account.to_string(),
                ConfidentialBalanceKeys {
                    aes_key: Some(keys.aes_key),
                    elgamal_secret_key: Some(keys.elgamal_secret_key),
                },
            )
            .await
            .expect("get_confidential_balance should succeed")
            .value;

        assert_eq!(balance.available, Some(4_200));
    }

    /// The pending balance is split across two ciphertexts to keep each within the
    /// u32 discrete-log decode range, so the recombination is only exercised by a
    /// value that spans both halves.
    #[test]
    fn test_confidential_pending_balance_recombines_lo_and_hi() {
        use bytemuck::bytes_of;
        use solana_zk_sdk::encryption::elgamal::ElGamalKeypair;
        use solana_zk_sdk_pod::encryption::elgamal::PodElGamalPubkey;
        use spl_token_2022_interface::extension::{
            BaseStateWithExtensionsMut, StateWithExtensionsMut,
            confidential_transfer::ConfidentialTransferAccount,
        };
        use surfpool_types::types::ConfidentialTransferAccountUpdate;

        let elgamal = ElGamalKeypair::new_rand();
        let aes_key = [3u8; 16];
        let mut account_data = build_confidential_token_account_data(
            &spl_token_2022_interface::state::Account {
                state: spl_token_2022_interface::state::AccountState::Initialized,
                ..Default::default()
            },
            false,
            &ConfidentialTransferAccountUpdate {
                elgamal_pubkey: bs58::encode(bytes_of(&PodElGamalPubkey::from(
                    elgamal.pubkey_owned(),
                )))
                .into_string(),
                aes_key: Some(bs58::encode(aes_key).into_string()),
                ..Default::default()
            },
        )
        .expect("confidential account should build");

        // 70_000 = 4_464 in the low 16 bits + 1 in the high half.
        let (pending_lo, pending_hi) = (4_464u64, 1u64);
        let mut state = StateWithExtensionsMut::<spl_token_2022_interface::state::Account>::unpack(
            &mut account_data,
        )
        .expect("account should unpack");
        let ext = state
            .get_extension_mut::<ConfidentialTransferAccount>()
            .expect("confidential extension should be present");
        ext.pending_balance_lo = elgamal.pubkey().encrypt_u64(pending_lo).into();
        ext.pending_balance_hi = elgamal.pubkey().encrypt_u64(pending_hi).into();

        let balance = decrypt_confidential_balances(
            &account_data,
            &ConfidentialBalanceKeys {
                aes_key: None,
                elgamal_secret_key: Some(
                    bs58::encode(<[u8; 32]>::from(elgamal.secret())).into_string(),
                ),
            },
        )
        .expect("pending balance should decrypt");

        assert_eq!(balance.pending, Some(70_000));
        assert_eq!(
            balance.available, None,
            "available should be absent when no aesKey is supplied"
        );

        // A foreign ElGamal secret key must fail rather than decrypt to some other
        // number. This only holds against a non-zero pending balance: the all-zero
        // ciphertext a freshly configured account carries is the identity point and
        // decodes to 0 under any key.
        let foreign = ElGamalKeypair::new_rand();
        assert!(
            decrypt_confidential_balances(
                &account_data,
                &ConfidentialBalanceKeys {
                    aes_key: None,
                    elgamal_secret_key: Some(
                        bs58::encode(<[u8; 32]>::from(foreign.secret())).into_string(),
                    ),
                },
            )
            .is_err(),
            "a foreign elgamalSecretKey should fail rather than decrypt"
        );
    }

    /// Signing the seed messages over a token account address is what scopes the keys
    /// to that account: the same wallet gets different keys per account, and the same
    /// ones every time for a given account.
    #[tokio::test(flavor = "multi_thread")]
    async fn test_derive_confidential_keys_are_deterministic_and_account_scoped() {
        let client = TestSetup::new(SurfnetCheatcodesRpc::empty());
        let owner = Keypair::new();
        let token_account = Pubkey::new_unique();

        let derive = |token_account: Pubkey| {
            let signature = confidential_key_signature(&owner, &token_account);
            client
                .rpc
                .derive_confidential_keys(Some(client.context.clone()), signature)
                .expect("key derivation should succeed")
                .value
        };

        assert_eq!(derive(token_account), derive(token_account));
        assert_ne!(derive(token_account), derive(Pubkey::new_unique()));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_get_confidential_balance_rejects_bad_input() {
        use surfpool_types::types::ConfidentialTransferAccountUpdate;

        let client = TestSetup::new(SurfnetCheatcodesRpc::empty());
        let owner = Keypair::new();
        let mint = Keypair::new();
        let token_program = spl_token_2022_interface::id();
        let token_account = get_associated_token_address_with_program_id(
            &owner.pubkey(),
            &mint.pubkey(),
            &token_program,
        );

        let signature = confidential_key_signature(&owner, &token_account);
        let keys = client
            .rpc
            .derive_confidential_keys(Some(client.context.clone()), signature)
            .expect("key derivation should succeed")
            .value;

        client
            .rpc
            .set_token_account(
                Some(client.context.clone()),
                owner.pubkey().to_string(),
                mint.pubkey().to_string(),
                TokenAccountUpdate {
                    confidential: Some(ConfidentialTransferAccountUpdate {
                        elgamal_pubkey: keys.elgamal_pubkey,
                        aes_key: Some(keys.aes_key),
                        amount: Some(10),
                        ..Default::default()
                    }),
                    ..Default::default()
                },
                Some(token_program.to_string()),
            )
            .await
            .expect("set_token_account should succeed");

        assert!(
            client
                .rpc
                .get_confidential_balance(
                    Some(client.context.clone()),
                    token_account.to_string(),
                    ConfidentialBalanceKeys::default(),
                )
                .await
                .is_err(),
            "reading with no keys at all should fail rather than return two nulls"
        );

        // A wrong AES key must fail the ciphertext's authentication tag rather than
        // silently decrypt to some other number.
        let foreign_signature = confidential_key_signature(&Keypair::new(), &token_account);
        let wrong_keys = client
            .rpc
            .derive_confidential_keys(Some(client.context.clone()), foreign_signature)
            .expect("key derivation should succeed")
            .value;
        assert!(
            client
                .rpc
                .get_confidential_balance(
                    Some(client.context.clone()),
                    token_account.to_string(),
                    ConfidentialBalanceKeys {
                        aes_key: Some(wrong_keys.aes_key),
                        elgamal_secret_key: None,
                    },
                )
                .await
                .is_err(),
            "the wrong aesKey should fail rather than decrypt"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn profile_transaction_refuses_an_unsanitary_transaction() {
        let client = TestSetup::new(SurfnetCheatcodesRpc::empty());
        let recent_blockhash = client
            .context
            .svm_locker
            .with_svm_reader(|svm| svm.latest_blockhash());

        for transaction in unsanitary_transactions(&Keypair::new(), recent_blockhash) {
            let error = client
                .rpc
                .profile_transaction(
                    Some(client.context.clone()),
                    base64::engine::general_purpose::STANDARD
                        .encode(bincode::serialize(&transaction).unwrap()),
                    None,
                    None,
                )
                .await
                .expect_err("an unsanitary transaction must be refused");
            assert_eq!(error.code, jsonrpc_core::ErrorCode::InvalidParams);
            assert_eq!(error.message, UNSANITARY_TRANSACTION_ERROR);
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_register_scenario_applies_overrides_when_the_next_slot_is_produced() {
        let client = TestSetup::new(SurfnetCheatcodesRpc::empty());
        let (account_pubkey, instance) = client
            .context
            .svm_locker
            .with_svm_writer(scheduled_override_fixture);
        let account = || {
            client.context.svm_locker.with_svm_reader(|svm_reader| {
                svm_reader
                    .inner
                    .get_account(&account_pubkey)
                    .unwrap()
                    .unwrap()
            })
        };
        let scheduled_slots = || {
            client
                .context
                .svm_locker
                .with_svm_reader(|svm_reader| svm_reader.scheduled_overrides.keys().unwrap())
        };
        let before = account();
        let mut scenario = Scenario::new("next slot".to_string(), String::new());
        scenario.add_override(instance);

        let response = client
            .rpc
            .register_scenario(Some(client.context.clone()), scenario, None)
            .await
            .expect("registering without a slot should succeed");

        assert_eq!(response.context.slot, 123);
        assert_eq!(account(), before, "registering must not apply anything");
        assert_eq!(scheduled_slots(), vec![124]);

        client
            .context
            .svm_locker
            .confirm_current_block(&None)
            .await
            .unwrap();

        assert_eq!(
            &account().data[UNHEALTHY_OFFSET..UNHEALTHY_OFFSET + 16],
            &1_234u128.to_le_bytes(),
            "producing slot 124 applies its override"
        );
        assert!(scheduled_slots().is_empty());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_register_scenario_rejects_a_produced_base_slot() {
        let client = TestSetup::new(SurfnetCheatcodesRpc::empty());
        let (_, instance) = client
            .context
            .svm_locker
            .with_svm_writer(scheduled_override_fixture);

        for produced_slot in [123, 100] {
            let mut scenario = Scenario::new("produced slot".to_string(), String::new());
            scenario.add_override(instance.clone());

            let error = client
                .rpc
                .register_scenario(Some(client.context.clone()), scenario, Some(produced_slot))
                .await
                .expect_err("a base slot that is already produced must be rejected");

            assert_eq!(error.code, jsonrpc_core::ErrorCode::InvalidParams);
            assert_eq!(
                error.message,
                format!("base slot {produced_slot} is already produced; the next slot is 124")
            );
        }
        let scheduled_slots = client
            .context
            .svm_locker
            .with_svm_reader(|svm_reader| svm_reader.scheduled_overrides.keys().unwrap());
        assert!(scheduled_slots.is_empty());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_register_scenario_rejects_a_relative_slot_that_overflows() {
        let client = TestSetup::new(SurfnetCheatcodesRpc::empty());
        let (_, instance) = client
            .context
            .svm_locker
            .with_svm_writer(scheduled_override_fixture);
        let mut scenario = Scenario::new("overflow".to_string(), String::new());
        scenario.add_override(instance.clone());
        let mut far = instance;
        far.scenario_relative_slot = u64::MAX;
        scenario.add_override(far);

        let error = client
            .rpc
            .register_scenario(Some(client.context.clone()), scenario, None)
            .await
            .expect_err("a relative slot that overflows must be rejected");

        assert_eq!(error.code, jsonrpc_core::ErrorCode::InvalidParams);
        let scheduled_slots = client
            .context
            .svm_locker
            .with_svm_reader(|svm_reader| svm_reader.scheduled_overrides.keys().unwrap());
        assert!(
            scheduled_slots.is_empty(),
            "nothing may be scheduled when one override is rejected"
        );
    }
}
