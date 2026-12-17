pub mod graduation_builder;

use std::collections::HashMap;

use solana_account::Account;
use solana_commitment_config::CommitmentConfig;
use solana_instruction::{AccountMeta, Instruction};
use solana_keypair::Keypair;
use solana_pubkey::Pubkey;
use solana_sdk_ids::system_program;
use solana_signer::Signer;
use solana_transaction::Transaction;
use surfpool_types::Idl;

use crate::{
    error::{SurfpoolError, SurfpoolResult},
    surfnet::{
        remote::SurfnetRemoteClient,
        svm::{AccountUpdatePolicy, SurfnetSvm},
    },
};

const PUMP_PROGRAM_ID: Pubkey =
    Pubkey::from_str_const("6EF8rrecthR5Dkzon8Nwu78hRvfCKubJ14M5uBEwF6P");
const PUMP_AMM_PROGRAM_ID: Pubkey =
    Pubkey::from_str_const("pAMMBay6oceH9fJKBRHGP5D4bD4sWpmSwMn52FMfXEA");
/// Pays the fee and the rent of the grown account.
const PAYER_LAMPORTS: u64 = 1_000_000_000;

/// Pump and PumpSwap grow an account to their current type with their own `extend_account` the
/// next time it is traded. An IDL write decodes the whole type, so a shorter account gets that
/// instruction on a copy of the local VM first. The extended account reaches the local VM only
/// with the override's write.
pub async fn extend_short_pump_account(
    svm: &mut SurfnetSvm,
    remote_ctx: &Option<(SurfnetRemoteClient, CommitmentConfig)>,
    address: &Pubkey,
    account: Account,
    idl: &Idl,
) -> SurfpoolResult<Account> {
    let program = account.owner;
    if (program != PUMP_PROGRAM_ID && program != PUMP_AMM_PROGRAM_ID)
        || svm
            .get_forged_account_data(address, &account.data, idl, &HashMap::new())
            .is_ok()
    {
        return Ok(account);
    }
    let discriminator = idl
        .instructions
        .iter()
        .find(|instruction| instruction.name == "extend_account")
        .map(|instruction| instruction.discriminator.clone())
        .ok_or_else(|| SurfpoolError::internal("the IDL has no extend_account instruction"))?;
    load_program(svm, remote_ctx, &program).await?;

    let mut copy = svm.clone_for_profiling();
    // A transaction reads only the VM's memory, and after garbage collection the account can be
    // saved only in the database.
    copy.inner.set_account(*address, account.clone())?;
    let payer = Keypair::new();
    copy.inner
        .airdrop(&payer.pubkey(), PAYER_LAMPORTS)
        .map_err(|failed| {
            SurfpoolError::internal(format!("funding the payer failed: {:?}", failed.err))
        })?;
    let extend = Instruction {
        program_id: program,
        accounts: vec![
            AccountMeta::new(*address, false),
            AccountMeta::new(payer.pubkey(), true),
            AccountMeta::new_readonly(system_program::ID, false),
            AccountMeta::new_readonly(
                Pubkey::find_program_address(&[b"__event_authority"], &program).0,
                false,
            ),
            AccountMeta::new_readonly(program, false),
        ],
        data: discriminator,
    };
    let transaction = Transaction::new_signed_with_payer(
        &[extend],
        Some(&payer.pubkey()),
        &[&payer],
        copy.inner.svm.latest_blockhash(),
    );
    copy.inner.send_transaction(transaction).map_err(|failed| {
        SurfpoolError::internal(format!(
            "extend_account on {address} failed: {:?}; logs: {:?}",
            failed.err, failed.meta.logs
        ))
    })?;

    let extended = copy
        .inner
        .get_account(address)?
        .ok_or_else(|| SurfpoolError::internal(format!("extend_account removed {address}")))?;
    if extended.owner != account.owner
        || extended.data.len() <= account.data.len()
        || !extended.data.starts_with(&account.data)
    {
        return Err(SurfpoolError::internal(format!(
            "extend_account on {address} did not only append to the account"
        )));
    }
    Ok(extended)
}

/// Puts the program and its program data into the VM's memory, from the database when garbage
/// collection left them only there, or else from the datasource.
async fn load_program(
    svm: &mut SurfnetSvm,
    remote_ctx: &Option<(SurfnetRemoteClient, CommitmentConfig)>,
    program: &Pubkey,
) -> SurfpoolResult<()> {
    let local = svm.inner.get_account_result(program)?;
    if !local.is_none() {
        return svm.apply_account_update(local, AccountUpdatePolicy::HydrateIfAbsent);
    }
    if svm.offline_accounts.contains_key(&program.to_string())? {
        return Err(SurfpoolError::internal(format!(
            "{program} is offline and missing locally"
        )));
    }
    let (client, commitment) = remote_ctx.as_ref().ok_or_else(|| {
        SurfpoolError::internal(format!(
            "{program} is missing locally and there is no datasource"
        ))
    })?;
    let fetched = client.get_account(program, *commitment).await?;
    svm.apply_account_update(fetched, AccountUpdatePolicy::HydrateIfAbsent)
}
