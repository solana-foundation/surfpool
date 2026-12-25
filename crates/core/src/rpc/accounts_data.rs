use jsonrpc_core::{BoxFuture, Result};
use jsonrpc_derive::rpc;
use solana_account_decoder::{
    UiAccount,
    parse_token::{UiTokenAmount, token_amount_to_ui_amount_v3},
};
use solana_client::{
    rpc_config::{RpcAccountInfoConfig, RpcContextConfig},
    rpc_response::RpcBlockCommitment,
};
use solana_clock::Slot;
use solana_commitment_config::CommitmentConfig;
use solana_rpc_client_api::response::Response as RpcResponse;
use solana_runtime::commitment::BlockCommitmentArray;
use spl_token_2022_interface::extension::StateWithExtensions;

use super::{RunloopContext, SurfnetRpcContext};
use crate::{
    error::{SurfpoolError, SurfpoolResult},
    rpc::{
        State,
        utils::{MAX_MULTIPLE_ACCOUNTS, verify_input_count, verify_pubkey},
    },
    surfnet::{
        locker::{SvmAccessContext, is_supported_token_program},
        svm::spl_token_additional_data,
    },
    types::TokenAccount,
};

#[rpc]
pub trait AccountsData {
    type Metadata;

    /// Returns detailed information about an account given its public key.
    ///
    /// This method queries the blockchain for the account associated with the provided
    /// public key string. It can be used to inspect balances, ownership, and program-related metadata.
    ///
    /// ## Parameters
    /// - `pubkey_str`: A base-58 encoded string representing the account's public key.
    /// - `config`: Optional configuration that controls encoding, commitment level,
    ///   data slicing, and other response details.
    ///
    /// ## Returns
    /// A [`RpcResponse`] containing an optional [`UiAccount`] object if the account exists.
    /// If the account does not exist, the response will contain `null`.
    ///
    /// ## Example Request (JSON-RPC)
    /// ```json
    /// {
    ///   "jsonrpc": "2.0",
    ///   "id": 1,
    ///   "method": "getAccountInfo",
    ///   "params": [
    ///     "9XQeWMPMPXwW1fzLEQeTTrfF5Eb9dj8Qs3tCPoMw3GiE",
    ///     {
    ///       "encoding": "jsonParsed",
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
    ///       "slot": 12345678
    ///     },
    ///     "value": {
    ///       "lamports": 10000000,
    ///       "data": {
    ///         "program": "spl-token",
    ///         "parsed": { ... },
    ///         "space": 165
    ///       },
    ///       "owner": "TokenkegQfeZyiNwAJbNbGKPFXCWuBvf9Ss623VQ5DA",
    ///       "executable": false,
    ///       "rentEpoch": 203,
    ///       "space": 165
    ///     }
    ///   },
    ///   "id": 1
    /// }
    /// ```
    ///
    /// ## Errors
    /// - Returns an error if the public key is malformed or invalid
    /// - Returns an internal error if the ledger cannot be accessed
    ///
    /// ## See also
    /// - [`UiAccount`]: A readable structure representing on-chain accounts
    #[rpc(meta, name = "getAccountInfo")]
    fn get_account_info(
        &self,
        meta: Self::Metadata,
        pubkey_str: String,
        config: Option<RpcAccountInfoConfig>,
    ) -> BoxFuture<Result<RpcResponse<Option<UiAccount>>>>;

    /// Returns commitment levels for a given block (slot).
    ///
    /// This method provides insight into how many validators have voted for a specific block
    /// and with what level of lockout. This can be used to analyze consensus progress and
    /// determine finality confidence.
    ///
    /// ## Parameters
    /// - `block`: The target slot (block) to query.
    ///
    /// ## Returns
    /// A [`RpcBlockCommitment`] whose `commitment` would be a [`BlockCommitmentArray`] of the
    /// stake voted at each lockout level. The surfnet has no votes, so, like an Agave validator
    /// running Alpenglow, it returns `null` commitment and zero total stake for every slot.
    ///
    /// ## Example Request (JSON-RPC)
    /// ```json
    /// {
    ///   "jsonrpc": "2.0",
    ///   "id": 1,
    ///   "method": "getBlockCommitment",
    ///   "params": [150000000]
    /// }
    /// ```
    ///
    /// ## Example Response
    /// ```json
    /// {
    ///   "jsonrpc": "2.0",
    ///   "result": {
    ///     "commitment": null,
    ///     "totalStake": 0
    ///   },
    ///   "id": 1
    /// }
    /// ```
    ///
    /// ## See also
    /// - [`BlockCommitmentArray`]: An array representing votes by lockout level
    /// - [`RpcBlockCommitment`]: Wrapper struct for the full response
    #[rpc(meta, name = "getBlockCommitment")]
    fn get_block_commitment(
        &self,
        meta: Self::Metadata,
        block: Slot,
    ) -> Result<RpcBlockCommitment<BlockCommitmentArray>>;

    /// Returns account information for multiple public keys in a single call.
    ///
    /// This method allows batching of account lookups for improved performance and fewer
    /// network roundtrips. It returns a list of `UiAccount` values in the same order as
    /// the provided public keys.
    ///
    /// ## Parameters
    /// - `pubkey_strs`: A list of base-58 encoded public key strings representing accounts to query.
    /// - `config`: Optional configuration to control encoding, commitment level, data slicing, etc.
    ///
    /// ## Returns
    /// A [`RpcResponse`] wrapping a vector of optional [`UiAccount`] objects.
    /// Each element in the response corresponds to the public key at the same index in the request.
    /// If an account is not found, the corresponding entry will be `null`.
    ///
    /// ## Example Request (JSON-RPC)
    /// ```json
    /// {
    ///   "jsonrpc": "2.0",
    ///   "id": 1,
    ///   "method": "getMultipleAccounts",
    ///   "params": [
    ///     [
    ///       "9XQeWMPMPXwW1fzLEQeTTrfF5Eb9dj8Qs3tCPoMw3GiE",
    ///       "3nN8SBQ2HqTDNnaCzryrSv4YHd4d6GpVCEyDhKMPxN4o"
    ///     ],
    ///     {
    ///       "encoding": "jsonParsed",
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
    ///     "context": { "slot": 12345678 },
    ///     "value": [
    ///       {
    ///         "lamports": 10000000,
    ///         "data": {
    ///           "program": "spl-token",
    ///           "parsed": { ... },
    ///           "space": 165
    ///         },
    ///         "owner": "TokenkegQfeZyiNwAJbNbGKPFXCWuBvf9Ss623VQ5DA",
    ///         "executable": false,
    ///         "rentEpoch": 203,
    ///         "space": 165
    ///       },
    ///       null
    ///     ]
    ///   },
    ///   "id": 1
    /// }
    /// ```
    ///
    /// ## Errors
    /// - If any public key is malformed or invalid, the entire call may fail.
    /// - Returns an internal error if the ledger cannot be accessed or some accounts are purged.
    ///
    /// ## See also
    /// - [`UiAccount`]: Human-readable representation of an account
    /// - [`get_account_info`]: Use when querying a single account
    #[rpc(meta, name = "getMultipleAccounts")]
    fn get_multiple_accounts(
        &self,
        meta: Self::Metadata,
        pubkey_strs: Vec<String>,
        config: Option<RpcAccountInfoConfig>,
    ) -> BoxFuture<Result<RpcResponse<Vec<Option<UiAccount>>>>>;

    /// Returns the balance of a token account, given its public key.
    ///
    /// This method fetches the token balance of an account, including its amount and
    /// user-friendly information (like the UI amount in human-readable format). It is useful
    /// for token-related applications, such as checking balances in wallets or exchanges.
    ///
    /// ## Parameters
    /// - `pubkey_str`: The base-58 encoded string of the public key of the token account.
    /// - `commitment`: Optional commitment configuration to specify the desired confirmation level of the query.
    ///
    /// ## Returns
    /// A [`RpcResponse`] containing the token balance in a [`UiTokenAmount`] struct.
    /// If the account doesn't hold any tokens or is invalid, the response will contain `null`.
    ///
    /// ## Example Request (JSON-RPC)
    /// ```json
    /// {
    ///   "jsonrpc": "2.0",
    ///   "id": 1,
    ///   "method": "getTokenAccountBalance",
    ///   "params": [
    ///     "3nN8SBQ2HqTDNnaCzryrSv4YHd4d6GpVCEyDhKMPxN4o",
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
    ///       "slot": 12345678
    ///     },
    ///     "value": {
    ///       "uiAmount": 100.0,
    ///       "decimals": 6,
    ///       "amount": "100000000",
    ///       "uiAmountString": "100.000000"
    ///     }
    ///   },
    ///   "id": 1
    /// }
    /// ```
    ///
    /// ## Errors
    /// - If the provided public key is invalid or does not exist.
    /// - If the account is not a valid token account or does not hold any tokens.
    ///
    /// ## See also
    /// - [`UiTokenAmount`]: Represents the token balance in user-friendly format.
    #[rpc(meta, name = "getTokenAccountBalance")]
    fn get_token_account_balance(
        &self,
        meta: Self::Metadata,
        pubkey_str: String,
        commitment: Option<CommitmentConfig>,
    ) -> BoxFuture<Result<RpcResponse<Option<UiTokenAmount>>>>;

    /// Returns the total supply of a token, given its mint address.
    ///
    /// This method provides the total circulating supply of a specific token, including the raw
    /// amount and human-readable UI-formatted values. It can be useful for tracking token issuance
    /// and verifying the supply of a token on-chain.
    ///
    /// ## Parameters
    /// - `mint_str`: The base-58 encoded string of the mint address for the token.
    /// - `commitment`: Optional commitment configuration to specify the desired confirmation level of the query.
    ///
    /// ## Returns
    /// A [`RpcResponse`] containing the total token supply in a [`UiTokenAmount`] struct.
    /// If the token does not exist or is invalid, the response will return an error.
    ///
    /// ## Example Request (JSON-RPC)
    /// ```json
    /// {
    ///   "jsonrpc": "2.0",
    ///   "id": 1,
    ///   "method": "getTokenSupply",
    ///   "params": [
    ///     "So11111111111111111111111111111111111111112",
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
    ///       "slot": 12345678
    ///     },
    ///     "value": {
    ///       "uiAmount": 1000000000.0,
    ///       "decimals": 6,
    ///       "amount": "1000000000000000",
    ///       "uiAmountString": "1000000000.000000"
    ///     }
    ///   },
    ///   "id": 1
    /// }
    /// ```
    ///
    /// ## Errors
    /// - If the mint address is invalid or does not correspond to a token.
    /// - If the token supply cannot be fetched due to network issues or node synchronization problems.
    ///
    /// ## See also
    /// - [`UiTokenAmount`]: Represents the token balance or supply in a user-friendly format.
    #[rpc(meta, name = "getTokenSupply")]
    fn get_token_supply(
        &self,
        meta: Self::Metadata,
        mint_str: String,
        commitment: Option<CommitmentConfig>,
    ) -> BoxFuture<Result<RpcResponse<UiTokenAmount>>>;
}

#[derive(Clone)]
pub struct SurfpoolAccountsDataRpc;
impl AccountsData for SurfpoolAccountsDataRpc {
    type Metadata = Option<RunloopContext>;

    fn get_account_info(
        &self,
        meta: Self::Metadata,
        pubkey_str: String,
        config: Option<RpcAccountInfoConfig>,
    ) -> BoxFuture<Result<RpcResponse<Option<UiAccount>>>> {
        let config = config.unwrap_or_default();
        let pubkey = match verify_pubkey(&pubkey_str) {
            Ok(res) => res,
            Err(e) => return e.into(),
        };
        #[cfg(feature = "prometheus")]
        let rpc_start = std::time::Instant::now();

        let SurfnetRpcContext {
            svm_locker,
            remote_ctx,
        } = match meta.get_rpc_context(config.commitment.unwrap_or_default()) {
            Ok(res) => res,
            Err(e) => return e.into(),
        };

        Box::pin(async move {
            // Refuse before asking the datasource; the value's guard reads the slot again.
            svm_locker.read_slot(config.commitment, config.min_context_slot)?;
            let SvmAccessContext {
                inner: account_update,
                ..
            } = svm_locker.get_account(&remote_ctx, &pubkey, None).await?;

            #[cfg(feature = "prometheus")]
            if let Some(m) = crate::telemetry::metrics() {
                m.record_rpc_request("getAccountInfo", rpc_start.elapsed().as_millis() as u64);
            }
            let at = RpcContextConfig {
                commitment: config.commitment,
                min_context_slot: config.min_context_slot,
            };
            let mut response = svm_locker.encode_accounts_at(at, vec![account_update], &config)?;
            Ok(RpcResponse {
                context: response.context,
                value: response.value.pop().flatten(),
            })
        })
    }

    fn get_multiple_accounts(
        &self,
        meta: Self::Metadata,
        pubkeys_str: Vec<String>,
        config: Option<RpcAccountInfoConfig>,
    ) -> BoxFuture<Result<RpcResponse<Vec<Option<UiAccount>>>>> {
        if let Err(e) = verify_input_count(pubkeys_str.len(), MAX_MULTIPLE_ACCOUNTS) {
            return e.into();
        }
        let config = config.unwrap_or_default();
        let pubkeys = match pubkeys_str
            .iter()
            .map(|s| verify_pubkey(s))
            .collect::<SurfpoolResult<Vec<_>>>()
        {
            Ok(p) => p,
            Err(e) => return e.into(),
        };

        let SurfnetRpcContext {
            svm_locker,
            remote_ctx,
        } = match meta.get_rpc_context(config.commitment.unwrap_or_default()) {
            Ok(res) => res,
            Err(e) => return e.into(),
        };

        #[cfg(feature = "prometheus")]
        let rpc_start = std::time::Instant::now();

        Box::pin(async move {
            // Refuse before asking the datasource; the value's guard reads the slot again.
            svm_locker.read_slot(config.commitment, config.min_context_slot)?;
            let SvmAccessContext {
                inner: account_updates,
                ..
            } = svm_locker
                .get_multiple_accounts(&remote_ctx, &pubkeys, None)
                .await?;

            #[cfg(feature = "prometheus")]
            if let Some(m) = crate::telemetry::metrics() {
                m.record_rpc_request(
                    "getMultipleAccounts",
                    rpc_start.elapsed().as_millis() as u64,
                );
            }

            // Order is already preserved by get_multiple_accounts.
            let at = RpcContextConfig {
                commitment: config.commitment,
                min_context_slot: config.min_context_slot,
            };
            Ok(svm_locker.encode_accounts_at(at, account_updates, &config)?)
        })
    }

    fn get_block_commitment(
        &self,
        meta: Self::Metadata,
        block: Slot,
    ) -> Result<RpcBlockCommitment<BlockCommitmentArray>> {
        // Agave answers null rather than an error, so only warn about a likely mistake.
        if let Ok(svm_locker) = meta.get_svm_locker() {
            let tip = svm_locker.get_latest_absolute_slot();
            if block > tip {
                log::warn!("getBlockCommitment: slot {block} is ahead of the chain tip ({tip})");
            }
        }
        Ok(RpcBlockCommitment {
            commitment: None,
            total_stake: 0,
        })
    }

    // SPL Token-specific RPC endpoints
    // See https://github.com/solana-labs/solana-program-library/releases/tag/token-v2.0.0 for
    // program details

    fn get_token_account_balance(
        &self,
        meta: Self::Metadata,
        pubkey_str: String,
        commitment: Option<CommitmentConfig>,
    ) -> BoxFuture<Result<RpcResponse<Option<UiTokenAmount>>>> {
        let pubkey = match verify_pubkey(&pubkey_str) {
            Ok(res) => res,
            Err(e) => return e.into(),
        };

        let SurfnetRpcContext {
            svm_locker,
            remote_ctx,
        } = match meta.get_rpc_context(commitment.unwrap_or_default()) {
            Ok(res) => res,
            Err(e) => return e.into(),
        };

        Box::pin(async move {
            let token_account_result = svm_locker
                .get_account(&remote_ctx, &pubkey, None)
                .await?
                .inner;
            // The token account as of the read slot names the mint. A write while the mint is
            // fetched can change that, so read again until the two agree.
            let mut mint = None;
            loop {
                let mint_account_result = match mint {
                    Some(mint) => Some(
                        svm_locker
                            .get_account(&remote_ctx, &mint, None)
                            .await?
                            .inner,
                    ),
                    None => None,
                };
                let read = svm_locker.with_svm_reader(|svm| {
                    let read = svm.read_slot(commitment, None)?;
                    let token_account = svm
                        .account_at(read.slot(), token_account_result.clone())?
                        .map_account()?;
                    if !is_supported_token_program(&token_account.owner) {
                        return Err(SurfpoolError::invalid_account_data(
                            pubkey,
                            "Account is not owned by Token or Token-2022 program",
                            None::<String>,
                        )
                        .into());
                    }
                    let token_account = TokenAccount::unpack(&token_account.data)?;
                    let Some(mint_account_result) =
                        mint_account_result.filter(|_| mint == Some(token_account.mint()))
                    else {
                        return Ok(Err(token_account.mint()));
                    };
                    let mint_account = svm
                        .account_at(read.slot(), mint_account_result)?
                        .map_account()?;
                    if !is_supported_token_program(&mint_account.owner) {
                        return Err(SurfpoolError::invalid_account_data(
                            token_account.mint(),
                            "Mint account is not owned by Token or Token-2022 program",
                            None::<String>,
                        )
                        .into());
                    }
                    let mint_data = spl_token_additional_data(
                        &mint_account.data,
                        svm.clock_at(read.slot())?.unix_timestamp,
                    )
                    .ok_or_else(SurfpoolError::unpack_mint_account)?;
                    let amount = token_amount_to_ui_amount_v3(token_account.amount(), &mint_data);
                    Ok::<_, jsonrpc_core::Error>(Ok(read.respond(Some(amount))))
                })?;
                match read {
                    Ok(response) => return Ok(response),
                    Err(token_mint) => mint = Some(token_mint),
                }
            }
        })
    }

    fn get_token_supply(
        &self,
        meta: Self::Metadata,
        mint_str: String,
        commitment: Option<CommitmentConfig>,
    ) -> BoxFuture<Result<RpcResponse<UiTokenAmount>>> {
        let mint_pubkey = match verify_pubkey(&mint_str) {
            Ok(pubkey) => pubkey,
            Err(e) => return e.into(),
        };

        let SurfnetRpcContext {
            svm_locker,
            remote_ctx,
        } = match meta.get_rpc_context(commitment.unwrap_or_default()) {
            Ok(res) => res,
            Err(e) => return e.into(),
        };

        Box::pin(async move {
            let mint_account_result = svm_locker
                .get_account(&remote_ctx, &mint_pubkey, None)
                .await?
                .inner;

            svm_locker.with_svm_reader(|svm| {
                let read = svm.read_slot(commitment, None)?;
                let mint_account = svm
                    .account_at(read.slot(), mint_account_result)?
                    .map_account()?;
                if !is_supported_token_program(&mint_account.owner) {
                    return Err(SurfpoolError::invalid_account_data(
                        mint_pubkey,
                        "Account is not a token mint account",
                        None::<String>,
                    )
                    .into());
                }

                let supply = StateWithExtensions::<spl_token_2022_interface::state::Mint>::unpack(
                    &mint_account.data,
                )
                .map_err(|_| SurfpoolError::unpack_mint_account())?
                .base
                .supply;
                let mint_data = spl_token_additional_data(
                    &mint_account.data,
                    svm.clock_at(read.slot())?.unix_timestamp,
                )
                .ok_or_else(SurfpoolError::unpack_mint_account)?;

                Ok(read.respond(token_amount_to_ui_amount_v3(supply, &mint_data)))
            })
        })
    }
}

#[cfg(test)]
mod tests {
    use solana_account::Account;
    use solana_account_decoder::{
        parse_account_data::SplTokenAdditionalDataV2, parse_token::token_amount_to_ui_amount_v3,
    };
    use solana_clock::Clock;
    use solana_keypair::Keypair;
    use solana_program_option::COption;
    use solana_program_pack::Pack;
    use solana_pubkey::Pubkey;
    use solana_signer::Signer;
    use solana_system_interface::instruction::create_account;
    use solana_transaction::Transaction;
    use spl_associated_token_account_interface::{
        address::get_associated_token_address_with_program_id,
        instruction::create_associated_token_account,
    };
    use spl_token_2022_interface::{
        extension::scaled_ui_amount::ScaledUiAmountConfig,
        instruction::{initialize_mint2, mint_to, transfer_checked},
    };
    use spl_token_interface::state::{Account as TokenAccount, AccountState, Mint};

    use super::*;
    use crate::{
        rpc::minimal::{Minimal, SurfpoolMinimalRpc},
        surfnet::{
            AccountSource, GetAccountResult, remote::SurfnetRemoteClient, svm::AccountUpdatePolicy,
        },
        tests::helpers::TestSetup,
    };

    #[ignore = "connection-required"]
    #[tokio::test(flavor = "multi_thread")]
    async fn test_get_token_account_balance() {
        let setup = TestSetup::new(SurfpoolAccountsDataRpc);

        let mint_pk = Pubkey::new_unique();

        let minimum_rent = setup.context.svm_locker.with_svm_reader(|svm_reader| {
            svm_reader
                .inner
                .minimum_balance_for_rent_exemption(Mint::LEN)
        });

        let mut data = [0; Mint::LEN];

        let default = Mint {
            decimals: 6,
            supply: 1000000000000000,
            is_initialized: true,
            ..Default::default()
        };
        default.pack_into_slice(&mut data);

        let mint_account = Account {
            lamports: minimum_rent,
            owner: spl_token_interface::ID,
            executable: false,
            rent_epoch: 0,
            data: data.to_vec(),
        };

        setup
            .context
            .svm_locker
            .apply_account_update(
                GetAccountResult::FoundAccount(mint_pk, mint_account, AccountSource::Generated),
                AccountUpdatePolicy::Authoritative,
            )
            .unwrap();

        let token_account_pk = Pubkey::new_unique();

        let minimum_rent = setup.context.svm_locker.with_svm_reader(|svm_reader| {
            svm_reader
                .inner
                .minimum_balance_for_rent_exemption(TokenAccount::LEN)
        });

        let mut data = [0; TokenAccount::LEN];

        let default = TokenAccount {
            mint: mint_pk,
            owner: spl_token_interface::ID,
            state: AccountState::Initialized,
            amount: 100 * 1000000,
            ..Default::default()
        };
        default.pack_into_slice(&mut data);

        let token_account = Account {
            lamports: minimum_rent,
            owner: spl_token_interface::ID,
            executable: false,
            rent_epoch: 0,
            data: data.to_vec(),
        };

        setup
            .context
            .svm_locker
            .apply_account_update(
                GetAccountResult::FoundAccount(
                    token_account_pk,
                    token_account,
                    AccountSource::Generated,
                ),
                AccountUpdatePolicy::Authoritative,
            )
            .unwrap();

        let res = setup
            .rpc
            .get_token_account_balance(Some(setup.context), token_account_pk.to_string(), None)
            .await
            .unwrap();

        assert_eq!(
            res.value.unwrap(),
            UiTokenAmount {
                amount: String::from("100000000"),
                decimals: 6,
                ui_amount: Some(100.0),
                ui_amount_string: String::from("100")
            }
        );
    }

    #[test]
    fn test_get_block_commitment_is_null_for_any_slot() {
        let setup = TestSetup::new(SurfpoolAccountsDataRpc);
        let current_slot = setup.context.svm_locker.get_latest_absolute_slot();

        // Like an Agave validator running Alpenglow, for past, current and future slots.
        for slot in [0, current_slot, current_slot + 1000] {
            assert_eq!(
                setup
                    .rpc
                    .get_block_commitment(Some(setup.context.clone()), slot),
                Ok(RpcBlockCommitment {
                    commitment: None,
                    total_stake: 0,
                })
            );
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_get_token_supply_with_real_mint() {
        let setup = TestSetup::new(SurfpoolAccountsDataRpc);

        let mint_pubkey = Pubkey::new_unique();

        // Create mint account data
        let mut mint_data = [0u8; Mint::LEN];
        let mint = Mint {
            mint_authority: COption::Some(Pubkey::new_unique()),
            supply: 1_000_000_000_000,
            decimals: 6,
            is_initialized: true,
            freeze_authority: COption::None,
        };
        Mint::pack(mint, &mut mint_data).unwrap();

        let mint_account = Account {
            lamports: setup.context.svm_locker.with_svm_reader(|svm_reader| {
                svm_reader
                    .inner
                    .minimum_balance_for_rent_exemption(Mint::LEN)
            }),
            data: mint_data.to_vec(),
            owner: spl_token_interface::id(),
            executable: false,
            rent_epoch: 0,
        };

        setup.context.svm_locker.with_svm_writer(|svm_writer| {
            svm_writer
                .set_account(&mint_pubkey, mint_account.clone())
                .unwrap();
        });

        let res = setup
            .rpc
            .get_token_supply(
                Some(setup.context),
                mint_pubkey.to_string(),
                Some(CommitmentConfig::confirmed()),
            )
            .await
            .unwrap();

        assert_eq!(res.value.amount, "1000000000000");
        assert_eq!(res.value.decimals, 6);
        assert_eq!(res.value.ui_amount_string, "1000000");
    }

    /// A Token-2022 mint with `ScaledUiAmount` (x1, becoming x2 at t=1000) and one holder
    /// of 1_000_000 raw units, written while the test clock is at t=123.
    fn set_scaled_mint(
        setup: &TestSetup<SurfpoolAccountsDataRpc>,
        decimals: u8,
    ) -> (Pubkey, Pubkey, ScaledUiAmountConfig) {
        use spl_token_2022_interface::{
            extension::{BaseStateWithExtensionsMut, ExtensionType, StateWithExtensionsMut},
            state::{Account as Token2022Account, AccountState, Mint as Token2022Mint},
        };
        let (mint, holder) = (Pubkey::new_unique(), Pubkey::new_unique());
        let len = ExtensionType::try_calculate_account_len::<Token2022Mint>(&[
            ExtensionType::ScaledUiAmount,
        ])
        .unwrap();
        let mut mint_data = vec![0; len];
        let mut state =
            StateWithExtensionsMut::<Token2022Mint>::unpack_uninitialized(&mut mint_data).unwrap();
        let config = state.init_extension::<ScaledUiAmountConfig>(true).unwrap();
        config.multiplier = 1.0.into();
        config.new_multiplier = 2.0.into();
        config.new_multiplier_effective_timestamp = 1_000.into();
        let config = *config;
        state.base = Token2022Mint {
            supply: 1_000_000,
            decimals,
            is_initialized: true,
            ..Default::default()
        };
        state.pack_base();
        state.init_account_type().unwrap();

        let mut holder_data = vec![0; Token2022Account::LEN];
        Token2022Account {
            mint,
            owner: Pubkey::new_unique(),
            amount: 1_000_000,
            state: AccountState::Initialized,
            ..Default::default()
        }
        .pack_into_slice(&mut holder_data);

        setup.context.svm_locker.with_svm_writer(|svm| {
            for (pubkey, data) in [(mint, mint_data), (holder, holder_data)] {
                let account = Account {
                    lamports: svm.inner.minimum_balance_for_rent_exemption(data.len()),
                    data,
                    owner: spl_token_2022_interface::id(),
                    executable: false,
                    rent_epoch: 0,
                };
                svm.set_account(&pubkey, account).unwrap();
            }
        });
        (mint, holder, config)
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_token_ui_amounts_apply_mint_extensions_at_current_clock() {
        use crate::rpc::accounts_scan::{AccountsScan, SurfpoolAccountsScanRpc};

        let setup = TestSetup::new(SurfpoolAccountsDataRpc);
        let (mint, holder, config) = set_scaled_mint(&setup, 6);
        // The new multiplier takes effect after the mint was indexed.
        setup.context.svm_locker.with_svm_writer(|svm| {
            let mut clock = svm.inner.get_sysvar::<solana_clock::Clock>();
            clock.unix_timestamp = 2_000;
            svm.inner.set_sysvar(&clock);
        });
        let expected = token_amount_to_ui_amount_v3(
            1_000_000,
            &SplTokenAdditionalDataV2 {
                decimals: 6,
                scaled_ui_amount_config: Some((config, 2_000)),
                ..Default::default()
            },
        );
        assert_eq!(expected.ui_amount, Some(2.0));

        let supply = setup
            .rpc
            .get_token_supply(Some(setup.context.clone()), mint.to_string(), None)
            .await
            .unwrap()
            .value;
        assert_eq!(supply, expected);

        let balance = setup
            .rpc
            .get_token_account_balance(Some(setup.context.clone()), holder.to_string(), None)
            .await
            .unwrap()
            .value;
        assert_eq!(balance, Some(expected.clone()));

        let largest = SurfpoolAccountsScanRpc
            .get_token_largest_accounts(Some(setup.context), mint.to_string(), None)
            .await
            .unwrap()
            .value;
        assert_eq!(largest.len(), 1);
        assert_eq!(largest[0].amount, expected);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_interest_bearing_amounts_accrue_to_current_clock() {
        use spl_token_2022_interface::{
            extension::{
                BaseStateWithExtensionsMut, ExtensionType, StateWithExtensionsMut,
                interest_bearing_mint::InterestBearingConfig,
            },
            state::{Account as Token2022Account, Mint as Token2022Mint},
        };

        let setup = TestSetup::new(SurfpoolAccountsDataRpc);
        let (mint, holder) = (Pubkey::new_unique(), Pubkey::new_unique());
        let t0 = setup
            .context
            .svm_locker
            .with_svm_reader(|svm| svm.inner.get_sysvar::<Clock>().unix_timestamp);
        let t1 = t0 + 365 * 24 * 60 * 60;

        let len = ExtensionType::try_calculate_account_len::<Token2022Mint>(&[
            ExtensionType::InterestBearingConfig,
        ])
        .unwrap();
        let mut mint_data = vec![0; len];
        let mut state =
            StateWithExtensionsMut::<Token2022Mint>::unpack_uninitialized(&mut mint_data).unwrap();
        let config = state.init_extension::<InterestBearingConfig>(true).unwrap();
        config.initialization_timestamp = t0.into();
        config.last_update_timestamp = t0.into();
        config.pre_update_average_rate = 500.into();
        config.current_rate = 500.into();
        let config = *config;
        state.base = Token2022Mint {
            supply: 1_000_000,
            decimals: 6,
            is_initialized: true,
            ..Default::default()
        };
        state.pack_base();
        state.init_account_type().unwrap();

        let mut holder_data = vec![0; Token2022Account::LEN];
        Token2022Account {
            mint,
            owner: Pubkey::new_unique(),
            amount: 1_000_000,
            state: spl_token_2022_interface::state::AccountState::Initialized,
            ..Default::default()
        }
        .pack_into_slice(&mut holder_data);

        setup.context.svm_locker.with_svm_writer(|svm| {
            for (pubkey, data) in [(mint, mint_data), (holder, holder_data)] {
                let account = Account {
                    lamports: svm.inner.minimum_balance_for_rent_exemption(data.len()),
                    data,
                    owner: spl_token_2022_interface::id(),
                    executable: false,
                    rent_epoch: 0,
                };
                svm.set_account(&pubkey, account).unwrap();
            }
            let mut clock = svm.inner.get_sysvar::<Clock>();
            clock.unix_timestamp = t1;
            svm.inner.set_sysvar(&clock);
        });

        let amount_at = |ts| {
            token_amount_to_ui_amount_v3(
                1_000_000,
                &SplTokenAdditionalDataV2 {
                    decimals: 6,
                    interest_bearing_config: Some((config, ts)),
                    ..Default::default()
                },
            )
        };
        let expected = amount_at(t1);
        assert_ne!(expected, amount_at(t0));

        let balance = setup
            .rpc
            .get_token_account_balance(Some(setup.context.clone()), holder.to_string(), None)
            .await
            .unwrap()
            .value;
        assert_eq!(balance, Some(expected.clone()));

        let account = setup
            .rpc
            .get_account_info(
                Some(setup.context),
                holder.to_string(),
                Some(RpcAccountInfoConfig {
                    encoding: Some(solana_account_decoder::UiAccountEncoding::JsonParsed),
                    ..Default::default()
                }),
            )
            .await
            .unwrap()
            .value
            .unwrap();
        let solana_account_decoder::UiAccountData::Json(parsed) = account.data else {
            panic!("holder was not jsonParsed");
        };
        assert_eq!(
            parsed.parsed["info"]["tokenAmount"],
            serde_json::to_value(&expected).unwrap()
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_get_token_supply_does_not_overflow_for_twenty_decimals() {
        let setup = TestSetup::new(SurfpoolAccountsDataRpc);
        let (mint, _, config) = set_scaled_mint(&setup, 20);
        let expected = token_amount_to_ui_amount_v3(
            1_000_000,
            &SplTokenAdditionalDataV2 {
                decimals: 20,
                scaled_ui_amount_config: Some((config, 123)),
                ..Default::default()
            },
        );

        let supply = setup
            .rpc
            .get_token_supply(Some(setup.context), mint.to_string(), None)
            .await
            .unwrap()
            .value;
        assert_eq!(supply, expected);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_invalid_pubkey_format() {
        let setup = TestSetup::new(SurfpoolAccountsDataRpc);

        // test various invalid pubkey formats
        let invalid_pubkeys = vec![
            "",
            "invalid",
            "123",
            "not-a-valid-base58-string!@#$",
            "11111111111111111111111111111111111111111111111111111111111111111",
            "invalid-base58-characters-ö",
        ];

        for invalid_pubkey in invalid_pubkeys {
            let res = setup
                .rpc
                .get_token_supply(
                    Some(setup.context.clone()),
                    invalid_pubkey.to_string(),
                    Some(CommitmentConfig::confirmed()),
                )
                .await;

            assert!(
                res.is_err(),
                "Should fail for invalid pubkey: '{}'",
                invalid_pubkey
            );

            let error_msg = res.unwrap_err().to_string();
            assert!(
                error_msg.contains("Invalid") || error_msg.contains("invalid"),
                "Error should mention invalidity for '{}': {}",
                invalid_pubkey,
                error_msg
            );
        }

        println!("✅ All invalid pubkey formats correctly rejected");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_nonexistent_account() {
        let setup = TestSetup::new(SurfpoolAccountsDataRpc);

        // valid pubkey format but nonexistent account
        let nonexistent_mint = Pubkey::new_unique();

        let res = setup
            .rpc
            .get_token_supply(
                Some(setup.context),
                nonexistent_mint.to_string(),
                Some(CommitmentConfig::confirmed()),
            )
            .await;

        assert!(res.is_err(), "Should fail for nonexistent account");

        let error_msg = res.unwrap_err().to_string();
        assert!(
            error_msg.contains("not found") || error_msg.contains("account"),
            "Error should mention account not found: {}",
            error_msg
        );

        println!("✅ Nonexistent account correctly rejected: {}", error_msg);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_invalid_mint_data() {
        let setup = TestSetup::new(SurfpoolAccountsDataRpc);

        let fake_mint = Pubkey::new_unique();

        setup.context.svm_locker.with_svm_writer(|svm_writer| {
            // create an account owned by SPL Token but with invalid data
            let invalid_mint_account = Account {
                lamports: 1000000,
                data: vec![0xFF; 50], // invalid mint data (random bytes)
                owner: spl_token_interface::id(),
                executable: false,
                rent_epoch: 0,
            };

            svm_writer
                .set_account(&fake_mint, invalid_mint_account)
                .unwrap();
        });

        let res = setup
            .rpc
            .get_token_supply(
                Some(setup.context),
                fake_mint.to_string(),
                Some(CommitmentConfig::confirmed()),
            )
            .await;

        assert!(
            res.is_err(),
            "Should fail for account with invalid mint data"
        );

        let error_msg = res.unwrap_err().to_string();
        assert!(
            error_msg.eq("Parse error: Failed to unpack mint account"),
            "Incorrect error received: {}",
            error_msg
        );

        println!("✅ Invalid mint data correctly rejected: {}", error_msg);
    }

    #[ignore = "requires-network"]
    #[tokio::test(flavor = "multi_thread")]
    async fn test_remote_rpc_failure() {
        // test with invalid remote RPC URL
        let bad_remote_client =
            SurfnetRemoteClient::new("https://invalid-url-that-doesnt-exist.com");
        let mut setup = TestSetup::new(SurfpoolAccountsDataRpc);
        setup.context.remote_rpc_client = Some(bad_remote_client);

        let nonexistent_mint = Pubkey::new_unique();

        let res = setup
            .rpc
            .get_token_supply(
                Some(setup.context),
                nonexistent_mint.to_string(),
                Some(CommitmentConfig::confirmed()),
            )
            .await;

        assert!(res.is_err(), "Should fail when remote RPC is unreachable");

        let error_msg = res.unwrap_err().to_string();
        println!("✅ Remote RPC failure handled: {}", error_msg);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_transfer_token() {
        // Create connection to local validator
        let client = TestSetup::new(SurfpoolAccountsDataRpc);
        let recent_blockhash = client
            .context
            .svm_locker
            .with_svm_reader(|svm_reader| svm_reader.latest_blockhash());

        // Generate a new keypair for the fee payer
        let fee_payer = Keypair::new();

        // Generate a second keypair for the token recipient
        let recipient = Keypair::new();

        // Airdrop 1 SOL to fee payer
        client
            .context
            .svm_locker
            .airdrop(&fee_payer.pubkey(), 1_000_000_000)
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

        // Instruction to create new account for mint (token 2022 program)
        let create_account_instruction = create_account(
            &fee_payer.pubkey(),             // payer
            &mint.pubkey(),                  // new account (mint)
            mint_rent,                       // lamports
            mint_space as u64,               // space
            &spl_token_2022_interface::id(), // program id
        );

        // Instruction to initialize mint account data
        let initialize_mint_instruction = initialize_mint2(
            &spl_token_2022_interface::id(),
            &mint.pubkey(),            // mint
            &fee_payer.pubkey(),       // mint authority
            Some(&fee_payer.pubkey()), // freeze authority
            2,                         // decimals
        )
        .unwrap();

        // Calculate the associated token account address for fee_payer
        let source_token_address = get_associated_token_address_with_program_id(
            &fee_payer.pubkey(),             // owner
            &mint.pubkey(),                  // mint
            &spl_token_2022_interface::id(), // program_id
        );

        // Instruction to create associated token account for fee_payer
        let create_source_ata_instruction = create_associated_token_account(
            &fee_payer.pubkey(),             // funding address
            &fee_payer.pubkey(),             // wallet address
            &mint.pubkey(),                  // mint address
            &spl_token_2022_interface::id(), // program id
        );

        // Calculate the associated token account address for recipient
        let destination_token_address = get_associated_token_address_with_program_id(
            &recipient.pubkey(),             // owner
            &mint.pubkey(),                  // mint
            &spl_token_2022_interface::id(), // program_id
        );

        // Instruction to create associated token account for recipient
        let create_destination_ata_instruction = create_associated_token_account(
            &fee_payer.pubkey(),             // funding address
            &recipient.pubkey(),             // wallet address
            &mint.pubkey(),                  // mint address
            &spl_token_2022_interface::id(), // program id
        );

        // Amount of tokens to mint (100 tokens with 2 decimal places)
        let amount = 100_00;

        // Create mint_to instruction to mint tokens to the source token account
        let mint_to_instruction = mint_to(
            &spl_token_2022_interface::id(),
            &mint.pubkey(),         // mint
            &source_token_address,  // destination
            &fee_payer.pubkey(),    // authority
            &[&fee_payer.pubkey()], // signer
            amount,                 // amount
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
            Some(&fee_payer.pubkey()),
            &[&fee_payer, &mint],
            recent_blockhash,
        );

        let (status_tx, _status_rx) = crossbeam_channel::unbounded();
        client
            .context
            .svm_locker
            .process_transaction(&None, transaction.into(), status_tx.clone(), false, true)
            .await
            .unwrap();

        println!("Mint Address: {}", mint.pubkey());
        println!("Recipient Address: {}", recipient.pubkey());
        println!("Source Token Account Address: {}", source_token_address);
        println!(
            "Destination Token Account Address: {}",
            destination_token_address
        );
        println!("Minted {} tokens to the source token account", amount);

        // Get the latest blockhash for the transfer transaction
        let recent_blockhash = client
            .context
            .svm_locker
            .with_svm_reader(|svm_reader| svm_reader.latest_blockhash());

        // Amount of tokens to transfer (0.50 tokens with 2 decimals)
        let transfer_amount = 50;

        // Create transfer_checked instruction to send tokens from source to destination
        let transfer_instruction = transfer_checked(
            &spl_token_2022_interface::id(), // program id
            &source_token_address,           // source
            &mint.pubkey(),                  // mint
            &destination_token_address,      // destination
            &fee_payer.pubkey(),             // owner of source
            &[&fee_payer.pubkey()],          // signers
            transfer_amount,                 // amount
            2,                               // decimals
        )
        .unwrap();

        // Create transaction for transferring tokens
        let transaction = Transaction::new_signed_with_payer(
            &[transfer_instruction],
            Some(&fee_payer.pubkey()),
            &[&fee_payer],
            recent_blockhash,
        );

        client
            .context
            .svm_locker
            .process_transaction(&None, transaction.clone().into(), status_tx, true, true)
            .await
            .unwrap();

        println!("Successfully transferred 0.50 tokens from sender to recipient");

        let source_balance = client
            .rpc
            .get_token_account_balance(
                Some(client.context.clone()),
                source_token_address.to_string(),
                Some(CommitmentConfig::processed()),
            )
            .await
            .unwrap();

        let destination_balance = client
            .rpc
            .get_token_account_balance(
                Some(client.context.clone()),
                destination_token_address.to_string(),
                Some(CommitmentConfig::processed()),
            )
            .await
            .unwrap();

        println!(
            "Source Token Account Balance: {} tokens ({})",
            source_balance.value.as_ref().unwrap().ui_amount.unwrap(),
            source_balance.value.as_ref().unwrap().amount
        );
        println!(
            "Destination Token Account Balance: {} tokens ({})",
            destination_balance
                .value
                .as_ref()
                .unwrap()
                .ui_amount
                .unwrap(),
            destination_balance.value.as_ref().unwrap().amount
        );

        assert_eq!(source_balance.value.unwrap().amount, "9950");
        assert_eq!(destination_balance.value.unwrap().amount, "50");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_get_account_info() {
        // Create connection to local validator
        let client = TestSetup::new(SurfpoolAccountsDataRpc);
        let recent_blockhash = client
            .context
            .svm_locker
            .with_svm_reader(|svm_reader| svm_reader.latest_blockhash());

        // Generate a new keypair for the fee payer
        let fee_payer = Keypair::new();

        // Generate a second keypair for the token recipient
        let recipient = Keypair::new();

        // Airdrop 1 SOL to fee payer
        client
            .context
            .svm_locker
            .airdrop(&fee_payer.pubkey(), 1_000_000_000)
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

        // Instruction to create new account for mint (token 2022 program)
        let create_account_instruction = create_account(
            &fee_payer.pubkey(),             // payer
            &mint.pubkey(),                  // new account (mint)
            mint_rent,                       // lamports
            mint_space as u64,               // space
            &spl_token_2022_interface::id(), // program id
        );

        // Instruction to initialize mint account data
        let initialize_mint_instruction = initialize_mint2(
            &spl_token_2022_interface::id(),
            &mint.pubkey(),            // mint
            &fee_payer.pubkey(),       // mint authority
            Some(&fee_payer.pubkey()), // freeze authority
            2,                         // decimals
        )
        .unwrap();

        // Calculate the associated token account address for fee_payer
        let source_token_address = get_associated_token_address_with_program_id(
            &fee_payer.pubkey(),             // owner
            &mint.pubkey(),                  // mint
            &spl_token_2022_interface::id(), // program_id
        );

        // Instruction to create associated token account for fee_payer
        let create_source_ata_instruction = create_associated_token_account(
            &fee_payer.pubkey(),             // funding address
            &fee_payer.pubkey(),             // wallet address
            &mint.pubkey(),                  // mint address
            &spl_token_2022_interface::id(), // program id
        );

        // Calculate the associated token account address for recipient
        let destination_token_address = get_associated_token_address_with_program_id(
            &recipient.pubkey(),             // owner
            &mint.pubkey(),                  // mint
            &spl_token_2022_interface::id(), // program_id
        );

        // Instruction to create associated token account for recipient
        let create_destination_ata_instruction = create_associated_token_account(
            &fee_payer.pubkey(),             // funding address
            &recipient.pubkey(),             // wallet address
            &mint.pubkey(),                  // mint address
            &spl_token_2022_interface::id(), // program id
        );

        // Amount of tokens to mint (100 tokens with 2 decimal places)
        let amount = 100_00;

        // Create mint_to instruction to mint tokens to the source token account
        let mint_to_instruction = mint_to(
            &spl_token_2022_interface::id(),
            &mint.pubkey(),         // mint
            &source_token_address,  // destination
            &fee_payer.pubkey(),    // authority
            &[&fee_payer.pubkey()], // signer
            amount,                 // amount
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
            Some(&fee_payer.pubkey()),
            &[&fee_payer, &mint],
            recent_blockhash,
        );

        let (status_tx, _status_rx) = crossbeam_channel::unbounded();
        // Send and confirm transaction
        client
            .context
            .svm_locker
            .process_transaction(&None, transaction.clone().into(), status_tx, true, true)
            .await
            .unwrap();

        println!("Mint Address: {}", mint.pubkey());
        println!("Recipient Address: {}", recipient.pubkey());
        println!("Source Token Account Address: {}", source_token_address);
        println!(
            "Destination Token Account Address: {}",
            destination_token_address
        );
        println!("Minted {} tokens to the source token account", amount);

        // Get the latest blockhash for the transfer transaction
        let recent_blockhash = client
            .context
            .svm_locker
            .with_svm_reader(|svm_reader| svm_reader.latest_blockhash());

        // Amount of tokens to transfer (0.50 tokens with 2 decimals)
        let transfer_amount = 50;

        // Create transfer_checked instruction to send tokens from source to destination
        let transfer_instruction = transfer_checked(
            &spl_token_2022_interface::id(), // program id
            &source_token_address,           // source
            &mint.pubkey(),                  // mint
            &destination_token_address,      // destination
            &fee_payer.pubkey(),             // owner of source
            &[&fee_payer.pubkey()],          // signers
            transfer_amount,                 // amount
            2,                               // decimals
        )
        .unwrap();

        // Create transaction for transferring tokens
        let transaction = Transaction::new_signed_with_payer(
            &[transfer_instruction],
            Some(&fee_payer.pubkey()),
            &[&fee_payer],
            recent_blockhash,
        );
        let (status_tx, _status_rx) = crossbeam_channel::unbounded();
        // Send and confirm transaction
        client
            .context
            .svm_locker
            .process_transaction(&None, transaction.clone().into(), status_tx, true, true)
            .await
            .unwrap();

        println!(
            "Successfully transferred 0.50 tokens from {} to {}",
            source_token_address, destination_token_address
        );

        let source_account_info = client
            .rpc
            .get_account_info(
                Some(client.context.clone()),
                source_token_address.to_string(),
                Some(RpcAccountInfoConfig {
                    encoding: Some(solana_account_decoder::UiAccountEncoding::JsonParsed),
                    // The transfer is processed; its block has not closed yet.
                    commitment: Some(CommitmentConfig::processed()),
                    ..Default::default()
                }),
            )
            .await
            .unwrap();

        let destination_account_info = client
            .rpc
            .get_account_info(
                Some(client.context.clone()),
                destination_token_address.to_string(),
                Some(RpcAccountInfoConfig {
                    encoding: Some(solana_account_decoder::UiAccountEncoding::JsonParsed),
                    // The transfer is processed; its block has not closed yet.
                    commitment: Some(CommitmentConfig::processed()),
                    ..Default::default()
                }),
            )
            .await
            .unwrap();

        println!("Source Account Info: {:?}", source_account_info);
        println!("Destination Account Info: {:?}", destination_account_info);

        let source_account = source_account_info.value.unwrap();
        if let solana_account_decoder::UiAccountData::Json(parsed) = source_account.data {
            let amount = parsed.parsed["info"]["tokenAmount"]["amount"]
                .as_str()
                .unwrap();
            assert_eq!(amount, "9950");
        } else {
            panic!("source account data was not in json parsed format");
        }

        let destination_account = destination_account_info.value.unwrap();
        if let solana_account_decoder::UiAccountData::Json(parsed) = destination_account.data {
            let amount = parsed.parsed["info"]["tokenAmount"]["amount"]
                .as_str()
                .unwrap();
            assert_eq!(amount, "50");
        } else {
            panic!("destination account data was not in json parsed format");
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_get_multiple_accounts_rejects_too_many_inputs() {
        let setup = TestSetup::new(SurfpoolAccountsDataRpc);

        let err = setup
            .rpc
            .get_multiple_accounts(
                Some(setup.context.clone()),
                vec!["invalid".to_string(); 101],
                None,
            )
            .await
            .unwrap_err();
        assert_eq!(err.code, jsonrpc_core::ErrorCode::InvalidParams);
        assert_eq!(err.message, "Too many inputs provided; max 100");

        let pubkeys = (0..100).map(|_| Pubkey::new_unique().to_string()).collect();
        let result = setup
            .rpc
            .get_multiple_accounts(Some(setup.context), pubkeys, None)
            .await
            .unwrap();
        assert_eq!(result.value.len(), 100);
    }

    #[ignore = "requires-network"]
    #[tokio::test(flavor = "multi_thread")]
    async fn test_get_multiple_accounts_with_remote_preserves_order() {
        // This test checks that order is preserved when mixing local and remote accounts
        let mut setup = TestSetup::new(SurfpoolAccountsDataRpc);

        // Add a remote client to trigger get_multiple_accounts_with_remote_fallback path
        let remote_client = SurfnetRemoteClient::new("https://api.mainnet-beta.solana.com");
        setup.context.remote_rpc_client = Some(remote_client);

        // Create three accounts with different lamport amounts
        let pk1 = Pubkey::new_unique();
        let pk2 = Pubkey::new_unique();
        let pk3 = Pubkey::new_unique();

        println!("{}", pk1);
        println!("{}", pk2);
        println!("{}", pk3);

        let account1 = Account {
            lamports: 1_000_000,
            data: vec![],
            owner: solana_pubkey::Pubkey::default(),
            executable: false,
            rent_epoch: 0,
        };

        let account3 = Account {
            lamports: 3_000_000,
            data: vec![],
            owner: solana_pubkey::Pubkey::default(),
            executable: false,
            rent_epoch: 0,
        };

        // Store only account1 and account3 locally (account2 will need remote fetch)
        setup
            .context
            .svm_locker
            .apply_account_update(
                GetAccountResult::FoundAccount(pk1, account1, AccountSource::Generated),
                AccountUpdatePolicy::Authoritative,
            )
            .unwrap();
        setup
            .context
            .svm_locker
            .apply_account_update(
                GetAccountResult::FoundAccount(pk3, account3, AccountSource::Generated),
                AccountUpdatePolicy::Authoritative,
            )
            .unwrap();

        // Request accounts in order: [pk1, pk2, pk3]
        // pk1 and pk3 are local, pk2 is missing (will try remote fetch and fail)
        let pubkeys_str = vec![pk1.to_string(), pk2.to_string(), pk3.to_string()];

        let response = setup
            .rpc
            .get_multiple_accounts(
                Some(setup.context),
                pubkeys_str,
                Some(RpcAccountInfoConfig::default()),
            )
            .await
            .unwrap();

        // Verify we got 3 results
        assert_eq!(response.value.len(), 3);

        println!("{:?}", response);

        // First account should be account1 with 1M lamports
        assert!(response.value[0].is_some());
        assert_eq!(
            response.value[0].as_ref().unwrap().lamports,
            1_000_000,
            "First element should be account1"
        );

        // Second account should be None (pk2 doesn't exist locally or remotely)
        assert!(
            response.value[1].is_none(),
            "Second element should be None for missing pk2"
        );

        // Third account should be account3 with 3M lamports
        assert!(response.value[2].is_some());
        assert_eq!(
            response.value[2].as_ref().unwrap().lamports,
            3_000_000,
            "Third element should be account3"
        );

        println!("✅ Account order preserved with remote: [1M lamports, None, 3M lamports]");
    }

    /// On a validator, account and token reads report the slot of the bank their commitment
    /// selects, the same bank `getSlot` reports.
    #[tokio::test(flavor = "multi_thread")]
    async fn account_reads_answer_for_the_slot_their_commitment_names() {
        use solana_client::rpc_config::{RpcLargestAccountsConfig, RpcSupplyConfig};

        use crate::rpc::accounts_scan::{AccountsScan, SurfpoolAccountsScanRpc};

        let setup = TestSetup::new(SurfpoolAccountsDataRpc);
        let (mint, holder, _) = set_scaled_mint(&setup, 6);
        let latest = setup.context.svm_locker.get_latest_absolute_slot();
        let depth = setup
            .context
            .svm_locker
            .with_svm_reader(|svm| svm.finalization_slot_threshold());
        let pubkey = Pubkey::new_unique().to_string();

        for (commitment, expected_slot) in [
            (CommitmentConfig::processed(), latest),
            (CommitmentConfig::confirmed(), latest - 1),
            (CommitmentConfig::finalized(), latest - depth),
        ] {
            let context_config = RpcContextConfig {
                commitment: Some(commitment),
                min_context_slot: None,
            };
            let account_config = RpcAccountInfoConfig {
                commitment: Some(commitment),
                ..Default::default()
            };

            let slots = [
                SurfpoolMinimalRpc
                    .get_slot(Some(setup.context.clone()), Some(context_config))
                    .unwrap(),
                setup
                    .rpc
                    .get_account_info(
                        Some(setup.context.clone()),
                        pubkey.clone(),
                        Some(account_config.clone()),
                    )
                    .await
                    .unwrap()
                    .context
                    .slot,
                setup
                    .rpc
                    .get_multiple_accounts(
                        Some(setup.context.clone()),
                        vec![pubkey.clone()],
                        Some(account_config),
                    )
                    .await
                    .unwrap()
                    .context
                    .slot,
                SurfpoolMinimalRpc
                    .get_balance(
                        Some(setup.context.clone()),
                        pubkey.clone(),
                        Some(context_config),
                    )
                    .await
                    .unwrap()
                    .context
                    .slot,
                setup
                    .rpc
                    .get_token_account_balance(
                        Some(setup.context.clone()),
                        holder.to_string(),
                        Some(commitment),
                    )
                    .await
                    .unwrap()
                    .context
                    .slot,
                setup
                    .rpc
                    .get_token_supply(
                        Some(setup.context.clone()),
                        mint.to_string(),
                        Some(commitment),
                    )
                    .await
                    .unwrap()
                    .context
                    .slot,
                SurfpoolAccountsScanRpc
                    .get_token_largest_accounts(
                        Some(setup.context.clone()),
                        mint.to_string(),
                        Some(commitment),
                    )
                    .await
                    .unwrap()
                    .context
                    .slot,
                SurfpoolAccountsScanRpc
                    .get_largest_accounts(
                        Some(setup.context.clone()),
                        Some(RpcLargestAccountsConfig {
                            commitment: Some(commitment),
                            ..Default::default()
                        }),
                    )
                    .await
                    .unwrap()
                    .context
                    .slot,
                SurfpoolAccountsScanRpc
                    .get_supply(
                        Some(setup.context.clone()),
                        Some(RpcSupplyConfig {
                            commitment: Some(commitment),
                            ..Default::default()
                        }),
                    )
                    .await
                    .unwrap()
                    .context
                    .slot,
            ];

            assert_eq!(slots, [expected_slot; 9], "{commitment:?}");
        }
    }

    /// Alpenglow finalizes a block once the next one closes; legacy consensus 31 blocks later.
    fn consensus(alpenglow: bool) -> surfpool_types::SvmFeatureConfig {
        let id = agave_feature_set::alpenglow::id();
        match alpenglow {
            true => surfpool_types::SvmFeatureConfig::new().enable(id),
            false => surfpool_types::SvmFeatureConfig::new().disable(id),
        }
    }

    /// Like Agave, a read at a commitment returns the accounts as they were at the slot it
    /// reports, so a transaction shows at a commitment once its block reaches it (#900). The
    /// Clock answers for that slot too.
    #[test_case::test_case(true; "alpenglow")]
    #[test_case::test_case(false; "legacy")]
    #[tokio::test(flavor = "multi_thread")]
    async fn account_reads_return_the_state_at_their_context_slot(alpenglow: bool) {
        use solana_account_decoder::UiAccountEncoding;
        use solana_client::rpc_config::RpcProgramAccountsConfig;
        use solana_rpc_client_api::response::OptionalContext;

        use crate::rpc::accounts_scan::{AccountsScan, SurfpoolAccountsScanRpc};

        let setup = TestSetup::new_with_features(SurfpoolAccountsDataRpc, consensus(alpenglow));
        let locker = &setup.context.svm_locker;
        let depth = locker.with_svm_reader(|svm| svm.finalization_slot_threshold());
        let (payer, recipient) = (Keypair::new(), Pubkey::new_unique());
        let funded = 1_000_000_000;
        locker.airdrop(&payer.pubkey(), funded).unwrap().unwrap();
        for _ in 0..=depth {
            locker.confirm_current_block(&None).await.unwrap();
        }
        let transfer = Transaction::new_signed_with_payer(
            &[solana_system_interface::instruction::transfer(
                &payer.pubkey(),
                &recipient,
                1_000_000,
            )],
            Some(&payer.pubkey()),
            &[&payer],
            locker.with_svm_reader(|svm| svm.latest_blockhash()),
        );
        let (status_tx, _status_rx) = crossbeam_channel::unbounded();
        locker
            .process_transaction(&None, transfer.into(), status_tx, false, true)
            .await
            .unwrap();
        let landed = locker.get_latest_absolute_slot();

        // The context slots of getAccountInfo, getMultipleAccounts, getBalance,
        // getProgramAccounts and of a Clock read; the recipient's lamports in the first, second
        // and fourth; the payer's in the second, third and fourth; and Clock.slot.
        let read = async |commitment| {
            let config = RpcAccountInfoConfig {
                commitment: Some(commitment),
                encoding: Some(UiAccountEncoding::Base64),
                ..Default::default()
            };
            let info = setup
                .rpc
                .get_account_info(
                    Some(setup.context.clone()),
                    recipient.to_string(),
                    Some(config.clone()),
                )
                .await
                .unwrap();
            let multiple = setup
                .rpc
                .get_multiple_accounts(
                    Some(setup.context.clone()),
                    vec![recipient.to_string(), payer.pubkey().to_string()],
                    Some(config.clone()),
                )
                .await
                .unwrap();
            let balance = SurfpoolMinimalRpc
                .get_balance(
                    Some(setup.context.clone()),
                    payer.pubkey().to_string(),
                    Some(RpcContextConfig {
                        commitment: Some(commitment),
                        min_context_slot: None,
                    }),
                )
                .await
                .unwrap();
            let OptionalContext::Context(scan) = SurfpoolAccountsScanRpc
                .get_program_accounts(
                    Some(setup.context.clone()),
                    solana_sdk_ids::system_program::id().to_string(),
                    Some(RpcProgramAccountsConfig {
                        account_config: config.clone(),
                        with_context: Some(true),
                        ..Default::default()
                    }),
                )
                .await
                .unwrap()
            else {
                panic!("getProgramAccounts dropped its context");
            };
            let scanned = |pubkey: Pubkey| {
                scan.value
                    .iter()
                    .find(|keyed| keyed.pubkey == pubkey.to_string())
                    .map(|keyed| keyed.account.lamports)
            };
            let clock = setup
                .rpc
                .get_account_info(
                    Some(setup.context.clone()),
                    solana_sdk_ids::sysvar::clock::ID.to_string(),
                    Some(config),
                )
                .await
                .unwrap();
            let clock_data = clock.value.unwrap().data.decode().unwrap();
            (
                [
                    info.context.slot,
                    multiple.context.slot,
                    balance.context.slot,
                    scan.context.slot,
                    clock.context.slot,
                ],
                [
                    info.value.map(|account| account.lamports),
                    multiple.value[0].as_ref().map(|account| account.lamports),
                    scanned(recipient),
                ],
                [
                    multiple.value[1].as_ref().unwrap().lamports,
                    balance.value,
                    scanned(payer.pubkey()).unwrap(),
                ],
                u64::from_le_bytes(clock_data[..8].try_into().unwrap()),
            )
        };
        let (_, _, [paid, ..], _) = read(CommitmentConfig::processed()).await;
        assert!(paid < funded - 1_000_000);

        let mut blocks = 0;
        loop {
            for commitment in [
                CommitmentConfig::processed(),
                CommitmentConfig::confirmed(),
                CommitmentConfig::finalized(),
            ] {
                let slot = locker.get_slot_for_commitment(&commitment);
                let (slots, recipient_lamports, payer_lamports, clock_slot) =
                    read(commitment).await;
                assert_eq!(slots, [slot; 5], "{commitment:?} after {blocks} blocks");
                assert_eq!(clock_slot, slot, "{commitment:?} after {blocks} blocks");
                let (expected_recipient, expected_payer) = match slot >= landed {
                    true => (Some(1_000_000), paid),
                    false => (None, funded),
                };
                assert_eq!(
                    (recipient_lamports, payer_lamports),
                    ([expected_recipient; 3], [expected_payer; 3]),
                    "{commitment:?} at slot {slot}, the transfer landed at {landed}"
                );
            }
            if locker.get_slot_for_commitment(&CommitmentConfig::finalized()) >= landed {
                break;
            }
            locker.confirm_current_block(&None).await.unwrap();
            blocks += 1;
        }
        assert_eq!(blocks, depth, "blocks until the transfer is finalized");
    }

    /// A cheatcode rewrites an account at every slot a read can still ask for: unlike a
    /// transaction's write, every commitment sees it at once. That holds for resets too.
    #[tokio::test(flavor = "multi_thread")]
    async fn cheatcode_writes_show_at_every_commitment() {
        let setup = TestSetup::new_with_features(SurfpoolAccountsDataRpc, consensus(true));
        let locker = &setup.context.svm_locker;
        let pubkey = Pubkey::new_unique();
        // The airdrop is a transaction: reads at older slots keep the account missing.
        locker.airdrop(&pubkey, 1_000_000_000).unwrap().unwrap();
        let read_at_every_commitment = || async {
            let mut balances = vec![];
            for commitment in [
                CommitmentConfig::processed(),
                CommitmentConfig::confirmed(),
                CommitmentConfig::finalized(),
            ] {
                let read = setup
                    .rpc
                    .get_account_info(
                        Some(setup.context.clone()),
                        pubkey.to_string(),
                        Some(RpcAccountInfoConfig {
                            commitment: Some(commitment),
                            ..Default::default()
                        }),
                    )
                    .await
                    .unwrap();
                balances.push(read.value.map(|account| account.lamports));
            }
            balances
        };

        locker.with_svm_writer(|svm| {
            let account = Account {
                lamports: 42_000_000,
                ..svm.get_account(&pubkey).unwrap().unwrap()
            };
            svm.set_account(&pubkey, account).unwrap();
        });
        assert_eq!(read_at_every_commitment().await, [Some(42_000_000); 3]);

        locker.airdrop(&pubkey, 1_000_000_000).unwrap().unwrap();
        locker.reset_account(pubkey, false).unwrap();
        assert_eq!(read_at_every_commitment().await, [None; 3]);
    }

    /// Like Agave's `get_additional_mint_data`, token amounts apply a mint's rate-based
    /// extensions at the clock of the slot a read reports, not the tip's (#904).
    #[tokio::test(flavor = "multi_thread")]
    async fn token_amounts_use_the_clock_of_their_context_slot() {
        use solana_account_decoder::{UiAccountData, UiAccountEncoding};
        use solana_client::rpc_config::RpcTokenAccountsFilter;
        use spl_token_2022_interface::{
            extension::{BaseStateWithExtensionsMut, StateWithExtensionsMut},
            state::Mint as Token2022Mint,
        };

        use crate::rpc::accounts_scan::{AccountsScan, SurfpoolAccountsScanRpc};

        let setup = TestSetup::new_with_features(SurfpoolAccountsDataRpc, consensus(true));
        let locker = &setup.context.svm_locker;
        let (mint, holder, _) = set_scaled_mint(&setup, 6);
        let owner = locker.with_svm_reader(|svm| {
            TokenAccount::unpack(&svm.get_account(&holder).unwrap().unwrap().data)
                .unwrap()
                .owner
        });
        locker.confirm_current_block(&None).await.unwrap();
        // The multiplier goes from 1.0 to 2.0 an hour from now; then the clock jumps past it.
        let now = locker.with_svm_reader(|svm| svm.inner.get_sysvar::<Clock>().unix_timestamp);
        locker.with_svm_writer(|svm| {
            let mut account = svm.get_account(&mint).unwrap().unwrap();
            let mut state =
                StateWithExtensionsMut::<Token2022Mint>::unpack(&mut account.data).unwrap();
            state
                .get_extension_mut::<ScaledUiAmountConfig>()
                .unwrap()
                .new_multiplier_effective_timestamp = (now + 3_600).into();
            svm.set_account(&mint, account).unwrap();
        });
        locker.confirm_current_block(&None).await.unwrap();
        locker.with_svm_writer(|svm| {
            let clock = svm.inner.get_sysvar::<Clock>();
            svm.apply_time_travel(Clock {
                unix_timestamp: now + 3_660,
                ..clock
            })
            .unwrap();
        });

        for (commitment, ui_amount) in [
            (CommitmentConfig::processed(), 2.0),
            (CommitmentConfig::confirmed(), 1.0),
            (CommitmentConfig::finalized(), 1.0),
        ] {
            let context = || Some(setup.context.clone());
            let parsed = RpcAccountInfoConfig {
                commitment: Some(commitment),
                encoding: Some(UiAccountEncoding::JsonParsed),
                ..Default::default()
            };
            let parsed_amount = |data: UiAccountData| {
                let UiAccountData::Json(parsed) = data else {
                    panic!("{commitment:?}: the holder was not parsed");
                };
                parsed.parsed["info"]["tokenAmount"]["uiAmount"].as_f64()
            };
            let amounts = [
                setup
                    .rpc
                    .get_token_account_balance(context(), holder.to_string(), Some(commitment))
                    .await
                    .unwrap()
                    .value
                    .unwrap()
                    .ui_amount,
                setup
                    .rpc
                    .get_token_supply(context(), mint.to_string(), Some(commitment))
                    .await
                    .unwrap()
                    .value
                    .ui_amount,
                SurfpoolAccountsScanRpc
                    .get_token_largest_accounts(context(), mint.to_string(), Some(commitment))
                    .await
                    .unwrap()
                    .value[0]
                    .amount
                    .ui_amount,
                parsed_amount(
                    setup
                        .rpc
                        .get_account_info(context(), holder.to_string(), Some(parsed.clone()))
                        .await
                        .unwrap()
                        .value
                        .unwrap()
                        .data,
                ),
                parsed_amount(
                    SurfpoolAccountsScanRpc
                        .get_token_accounts_by_owner(
                            context(),
                            owner.to_string(),
                            RpcTokenAccountsFilter::Mint(mint.to_string()),
                            Some(parsed),
                        )
                        .await
                        .unwrap()
                        .value[0]
                        .account
                        .data
                        .clone(),
                ),
            ];
            assert_eq!(amounts, [Some(ui_amount); 5], "{commitment:?}");
        }
    }

    /// A network reset rewinds the chain, so the versions saved before it must not answer the
    /// reads after it.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_network_reset_forgets_the_saved_versions() {
        let setup = TestSetup::new_with_features(SurfpoolAccountsDataRpc, consensus(true));
        let locker = &setup.context.svm_locker;
        let pubkey = Pubkey::new_unique();
        locker.with_svm_writer(|svm| svm.travel_to(10_000)).unwrap();
        locker.airdrop(&pubkey, 1_000_000_000).unwrap().unwrap();
        locker
            .with_svm_writer(|svm| {
                let epoch_schedule = crate::surfnet::svm::SurfnetSvm::default_epoch_schedule();
                svm.reset_network(
                    crate::surfnet::svm::SurfnetSvm::default_epoch_info(&epoch_schedule),
                    epoch_schedule,
                )
            })
            .unwrap();
        locker.airdrop(&pubkey, 2_000_000_000).unwrap().unwrap();
        locker.confirm_current_block(&None).await.unwrap();

        let balance = SurfpoolMinimalRpc
            .get_balance(
                Some(setup.context.clone()),
                pubkey.to_string(),
                Some(RpcContextConfig {
                    commitment: Some(CommitmentConfig::confirmed()),
                    min_context_slot: None,
                }),
            )
            .await
            .unwrap();
        assert!(balance.context.slot < 10_000);
        assert_eq!(balance.value, 2_000_000_000);
    }

    /// A token account closed after the read slot is still a token account at that slot: its
    /// balance and parsed amounts come from the version the read returns.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_token_account_closed_since_the_read_slot_still_reads_as_one() {
        use solana_account_decoder::{UiAccountData, UiAccountEncoding};
        use spl_token_2022_interface::state::Account as Token2022Account;

        let setup = TestSetup::new_with_features(SurfpoolAccountsDataRpc, consensus(true));
        let locker = &setup.context.svm_locker;
        let (mint, _, _) = set_scaled_mint(&setup, 6);
        let (owner, closed) = (Keypair::new(), Pubkey::new_unique());
        locker
            .airdrop(&owner.pubkey(), 1_000_000_000)
            .unwrap()
            .unwrap();
        locker.with_svm_writer(|svm| {
            let mut data = vec![0; Token2022Account::LEN];
            Token2022Account {
                mint,
                owner: owner.pubkey(),
                state: spl_token_2022_interface::state::AccountState::Initialized,
                ..Default::default()
            }
            .pack_into_slice(&mut data);
            let account = Account {
                lamports: svm.inner.minimum_balance_for_rent_exemption(data.len()),
                data,
                owner: spl_token_2022_interface::id(),
                executable: false,
                rent_epoch: 0,
            };
            svm.set_account(&closed, account).unwrap();
        });
        locker.confirm_current_block(&None).await.unwrap();
        let close = Transaction::new_signed_with_payer(
            &[spl_token_2022_interface::instruction::close_account(
                &spl_token_2022_interface::id(),
                &closed,
                &owner.pubkey(),
                &owner.pubkey(),
                &[],
            )
            .unwrap()],
            Some(&owner.pubkey()),
            &[&owner],
            locker.with_svm_reader(|svm| svm.latest_blockhash()),
        );
        let (status_tx, _status_rx) = crossbeam_channel::unbounded();
        locker
            .process_transaction(&None, close.into(), status_tx, false, true)
            .await
            .unwrap();

        let read = |commitment| RpcAccountInfoConfig {
            commitment: Some(commitment),
            encoding: Some(UiAccountEncoding::JsonParsed),
            ..Default::default()
        };
        let processed = setup
            .rpc
            .get_account_info(
                Some(setup.context.clone()),
                closed.to_string(),
                Some(read(CommitmentConfig::processed())),
            )
            .await
            .unwrap();
        assert!(processed.value.is_none(), "the close was processed");

        let confirmed = CommitmentConfig::confirmed();
        let balance = setup
            .rpc
            .get_token_account_balance(
                Some(setup.context.clone()),
                closed.to_string(),
                Some(confirmed),
            )
            .await
            .unwrap()
            .value
            .unwrap();
        assert_eq!((balance.amount.as_str(), balance.decimals), ("0", 6));
        let account = setup
            .rpc
            .get_account_info(
                Some(setup.context.clone()),
                closed.to_string(),
                Some(read(confirmed)),
            )
            .await
            .unwrap()
            .value
            .unwrap();
        let UiAccountData::Json(parsed) = account.data else {
            panic!("the closed token account was not parsed");
        };
        assert_eq!(parsed.parsed["info"]["tokenAmount"]["decimals"], 6);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn base58_account_reads_reject_data_over_128_bytes() {
        use jsonrpc_core::ErrorCode;
        use solana_account_decoder::{UiAccountData, UiAccountEncoding, UiDataSliceConfig};

        let setup = TestSetup::new(SurfpoolAccountsDataRpc);
        let pubkey = Pubkey::new_unique();
        setup.context.svm_locker.with_svm_writer(|svm| {
            svm.set_account(
                &pubkey,
                Account {
                    lamports: 1,
                    data: vec![7; 129],
                    owner: Pubkey::new_unique(),
                    executable: false,
                    rent_epoch: 0,
                },
            )
            .unwrap();
        });

        let message = "Encoded binary (base 58) data should be less than 128 bytes, please use Base64 encoding.";
        let config = RpcAccountInfoConfig {
            encoding: Some(UiAccountEncoding::Base58),
            ..Default::default()
        };

        let error = setup
            .rpc
            .get_account_info(
                Some(setup.context.clone()),
                pubkey.to_string(),
                Some(config.clone()),
            )
            .await
            .expect_err("base58 over 128 bytes must fail");
        assert_eq!(error.code, ErrorCode::InvalidRequest);
        assert_eq!(error.message, message);

        let error = setup
            .rpc
            .get_multiple_accounts(
                Some(setup.context.clone()),
                vec![pubkey.to_string()],
                Some(config),
            )
            .await
            .expect_err("base58 over 128 bytes must fail");
        assert_eq!(error.code, ErrorCode::InvalidRequest);
        assert_eq!(error.message, message);

        let sliced = RpcAccountInfoConfig {
            encoding: Some(UiAccountEncoding::Base58),
            data_slice: Some(UiDataSliceConfig {
                offset: 0,
                length: 128,
            }),
            ..Default::default()
        };
        let response = setup
            .rpc
            .get_account_info(Some(setup.context), pubkey.to_string(), Some(sliced))
            .await
            .expect("a 128 byte slice fits base58");
        let account = response.value.expect("the account should be returned");
        match account.data {
            UiAccountData::Binary(data, encoding) => {
                assert_eq!(encoding, UiAccountEncoding::Base58);
                assert_eq!(data, bs58::encode([7u8; 128]).into_string());
            }
            other => panic!("expected base58 account data, got {other:?}"),
        }
    }
}
