//! `attester import` command: the stellar CLI side of [`attester_import`].
//!
//! [`attester_import`]: crate::attester_import

use std::path::PathBuf;
use std::process::Command;

use anyhow::{bail, Context};
use lafiya_config::{
    validate_account_address, validate_source_account, ContractKind, NetworkConfig,
};
use serde_json::Value;
use sha2::{Digest, Sha256};
use stellar_xdr::{Limits, ReadXdr, TransactionEnvelope, TransactionExt};

use crate::attester_import::{
    build_report, diff_against_chain, execute, parse_and_validate, parse_json, plan, render_diff,
    BatchItem, ChainInfo, CsvRow, ImportBackend, Journal, PrepareError, Prepared,
};
use crate::audit;

/// Per-transaction network limits, shared with the contract budget tests.
const NETWORK_LIMITS: &str = include_str!("../../../config/network-limits.json");

/// Share of each limit a chunk may use, leaving room for state that grows
/// between simulation and inclusion.
const HEADROOM_PERCENT: u64 = 80;

#[derive(clap::Args, Debug)]
pub struct ImportArgs {
    /// CSV file (header `address,license_hash,region`), or a `.json` array of
    /// objects with the same fields
    file: PathBuf,
    /// Registrar account (G...) that authorizes the enrollments
    #[arg(long)]
    registrar: String,
    /// Stellar identity that signs and pays (defaults to the registrar)
    #[arg(long)]
    source: Option<String>,
    /// Print the exact diff against the chain and exit
    #[arg(long, default_value_t = false)]
    dry_run: bool,
    /// Continue an interrupted import from its journal
    #[arg(long, value_name = "JOURNAL")]
    resume: Option<PathBuf>,
    /// Submit without the confirmation prompt
    #[arg(long, default_value_t = false)]
    yes: bool,
}

/// Run `attester import`.
pub fn run(args: ImportArgs, network: &str, cfg: &NetworkConfig) -> anyhow::Result<()> {
    let contract_id = cfg
        .require_contract_id(network, ContractKind::AttesterRegistry)
        .map_err(|e| anyhow::anyhow!(e))?;
    validate_account_address("registrar", &args.registrar).context("invalid --registrar")?;
    let source = args.source.unwrap_or_else(|| args.registrar.clone());
    validate_source_account(&source).context("invalid --source")?;

    let text = std::fs::read_to_string(&args.file)
        .with_context(|| format!("cannot read {}", args.file.display()))?;
    let is_json = args
        .file
        .extension()
        .is_some_and(|e| e.eq_ignore_ascii_case("json"));
    let parsed = if is_json {
        parse_json(&text)
    } else {
        parse_and_validate(&text)
    };
    let rows = parsed.map_err(|errors| {
        for error in &errors {
            eprintln!("{error}");
        }
        anyhow::anyhow!("{} invalid row(s); nothing was submitted", errors.len())
    })?;

    let mut backend = StellarBackend {
        network,
        cfg,
        contract_id,
        source,
        registrar: args.registrar,
    };
    let diff = diff_against_chain(&rows, |address| backend.status(address))?;
    print!("{}", render_diff(&diff));
    if args.dry_run {
        return Ok(());
    }

    let mut journal = match &args.resume {
        Some(path) => Journal::resume(path)?,
        None => {
            let mut path = args.file.into_os_string();
            path.push(format!(".{network}.journal.json"));
            Journal::create(&PathBuf::from(path))?
        }
    };
    if !args.yes && !confirm()? {
        bail!("import aborted: not confirmed");
    }
    journal.reconcile(&diff)?;
    let outcomes = execute(&mut backend, plan(&diff), &mut journal)?;
    print!("{}", build_report(&outcomes));
    Ok(())
}

fn confirm() -> anyhow::Result<bool> {
    eprint!("Submit these changes? [y/N] ");
    let mut answer = String::new();
    std::io::stdin().read_line(&mut answer)?;
    Ok(matches!(answer.trim(), "y" | "Y" | "yes"))
}

struct StellarBackend<'a> {
    network: &'a str,
    cfg: &'a NetworkConfig,
    contract_id: &'a str,
    source: String,
    registrar: String,
}

impl StellarBackend<'_> {
    fn network_args(&self) -> [&str; 4] {
        [
            "--rpc-url",
            &self.cfg.rpc_url,
            "--network-passphrase",
            &self.cfg.network_passphrase,
        ]
    }

    /// `stellar contract invoke <mode> -- <function> <args>`
    fn invoke(&self, mode: &str, function: &str, args: &[String]) -> anyhow::Result<String> {
        let mut command = Command::new("stellar");
        command
            .args(["contract", "invoke", "--id", self.contract_id])
            .args(self.network_args())
            .args(["--source", &self.source, mode, "--", function])
            .args(args);
        output(command)
    }

    fn tx(&self, sub: &str, extra: &[&str], xdr: &str) -> anyhow::Result<String> {
        let mut command = Command::new("stellar");
        command
            .args(["tx", sub])
            .args(self.network_args())
            .args(extra)
            .arg(xdr);
        output(command)
    }

    fn call_args(&self, item: &BatchItem) -> anyhow::Result<Vec<String>> {
        let mut args = vec!["--registrar".to_string(), self.registrar.clone()];
        let mut info = |row: &CsvRow| {
            args.extend(["--attester".to_string(), row.address.clone()]);
            for (flag, value) in [
                ("--license_hash", &row.license_hash),
                ("--region", &row.region),
            ] {
                if let Some(value) = value {
                    args.extend([flag.to_string(), value.clone()]);
                }
            }
        };
        match item {
            BatchItem::AddWithInfo(row) | BatchItem::UpdateMetadata(row) => info(row),
            BatchItem::AddBatch(rows) => {
                let addresses: Vec<&str> = rows.iter().map(|r| r.address.as_str()).collect();
                args.extend([
                    "--attesters".to_string(),
                    serde_json::to_string(&addresses)?,
                ]);
            }
            BatchItem::Skip { .. } => bail!("a skipped row is never submitted"),
        }
        Ok(args)
    }
}

impl ImportBackend for StellarBackend<'_> {
    fn status(&mut self, address: &str) -> anyhow::Result<Option<ChainInfo>> {
        let out = self.invoke(
            "--send=no",
            "get_attester_status",
            &["--attester".to_string(), address.to_string()],
        )?;
        parse_status(&out).with_context(|| format!("unexpected status for {address}"))
    }

    fn prepare(&mut self, item: &BatchItem) -> Result<Prepared, PrepareError> {
        let args = self.call_args(item).map_err(PrepareError::Other)?;
        let unsigned = self
            .invoke("--build-only", item.operation(), &args)
            .map_err(PrepareError::Other)?;
        let simulated = self
            .tx("simulate", &["--source-account", &self.source], &unsigned)
            .map_err(|e| {
                if is_size_error(&e.to_string()) {
                    PrepareError::TooLarge(e.to_string())
                } else {
                    PrepareError::Other(e)
                }
            })?;
        if let Some(why) = over_limit(&simulated).map_err(PrepareError::Other)? {
            return Err(PrepareError::TooLarge(why));
        }
        let envelope = self
            .tx("sign", &["--sign-with-key", &self.source], &simulated)
            .map_err(PrepareError::Other)?;
        let tx_hash =
            tx_hash(&envelope, &self.cfg.network_passphrase).map_err(PrepareError::Other)?;
        Ok(Prepared { tx_hash, envelope })
    }

    fn send(&mut self, item: &BatchItem, prepared: &Prepared) -> anyhow::Result<()> {
        eprintln!("Submitting {} ({})", prepared.tx_hash, item.operation());
        let result = self.tx("send", &[], &prepared.envelope).map(|_| ());
        let outcome = match &result {
            Ok(()) => "success".to_string(),
            Err(e) => format!("failure: {e}"),
        };
        let call_args = self.call_args(item)?;
        let call_args: Vec<&str> = call_args.iter().map(String::as_str).collect();
        audit::append(
            &audit::default_path(),
            &audit::Operation {
                command: "attester import",
                network: self.network,
                contract: self.contract_id,
                function: item.operation(),
                args: &call_args,
                signer: Some(&self.source),
                tx_hash: Some(&prepared.tx_hash),
                outcome: &outcome,
            },
        )
        .map_or_else(|e| eprintln!("failed to write audit record: {e}"), |_| ());
        result
    }
}

fn output(mut command: Command) -> anyhow::Result<String> {
    let output = command
        .output()
        .context("failed to run stellar CLI (install with: cargo install --locked stellar-cli)")?;
    if !output.status.success() {
        bail!(
            "stellar CLI failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    Ok(String::from_utf8(output.stdout)?.trim().to_string())
}

/// Decode the JSON the stellar CLI prints for `get_attester_status`. A removed
/// attester keeps a tombstone on-chain and counts as missing.
fn parse_status(out: &str) -> anyhow::Result<Option<ChainInfo>> {
    let value: Value = serde_json::from_str(out)?;
    if value.is_null() {
        return Ok(None);
    }
    let info = value.get("info").context("missing `info`")?;
    let flag = |v: &Value, key: &str| {
        v.get(key)
            .and_then(Value::as_bool)
            .with_context(|| format!("missing `{key}`"))
    };
    if flag(info, "removed")? {
        return Ok(None);
    }
    let text = |key: &str| info.get(key).and_then(Value::as_str).map(str::to_string);
    Ok(Some(ChainInfo {
        license_hash: text("license_hash"),
        region: text("region"),
        suspended: flag(&value, "suspended")?,
    }))
}

/// Whether a simulation failed because the chunk is too big: a host budget
/// error, or the contract's `BatchTooLarge` (#8, regional registrars have a
/// lower cap).
fn is_size_error(message: &str) -> bool {
    ["Error(Budget, ExceededLimit)", "Error(Contract, #8)"]
        .iter()
        .any(|needle| message.contains(needle))
}

/// Compare a simulated envelope's resources with the network limits. Returns
/// the first exceeded resource.
fn over_limit(envelope_b64: &str) -> anyhow::Result<Option<String>> {
    let TransactionEnvelope::Tx(envelope) =
        TransactionEnvelope::from_xdr_base64(envelope_b64, Limits::none())?
    else {
        bail!("simulation returned an unexpected envelope type");
    };
    let TransactionExt::V1(data) = &envelope.tx.ext else {
        bail!("simulation returned no resource data");
    };
    let used = &data.resources;
    let writes = used.footprint.read_write.len() as u64;
    let reads = used.footprint.read_only.len() as u64 + writes;
    let limits: Value = serde_json::from_str(NETWORK_LIMITS)?;
    for (name, amount) in [
        ("cpu_instructions", u64::from(used.instructions)),
        ("ledger_read_entries", reads),
        ("ledger_read_bytes", u64::from(used.disk_read_bytes)),
        ("ledger_write_entries", writes),
        ("ledger_write_bytes", u64::from(used.write_bytes)),
    ] {
        let limit = limits[name]
            .as_u64()
            .with_context(|| format!("network-limits.json has no `{name}`"))?;
        if amount * 100 > limit * HEADROOM_PERCENT {
            return Ok(Some(format!("{name}: {amount} of {limit}")));
        }
    }
    Ok(None)
}

fn tx_hash(envelope_b64: &str, passphrase: &str) -> anyhow::Result<String> {
    let envelope = TransactionEnvelope::from_xdr_base64(envelope_b64, Limits::none())?;
    let network_id: [u8; 32] = Sha256::digest(passphrase.as_bytes()).into();
    Ok(hex::encode(envelope.hash(network_id)?))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn status_json_is_decoded() {
        assert_eq!(parse_status("null").unwrap(), None);
        let active =
            r#"{"info":{"license_hash":null,"region":"NG-LA","removed":false},"suspended":false}"#;
        assert_eq!(
            parse_status(active).unwrap().unwrap().region.as_deref(),
            Some("NG-LA")
        );
        let removed = active.replace(r#""removed":false"#, r#""removed":true"#);
        assert_eq!(parse_status(&removed).unwrap(), None);
        assert!(parse_status("{}").is_err());
    }

    #[test]
    fn only_size_failures_shrink_the_chunk() {
        assert!(is_size_error("HostError: Error(Budget, ExceededLimit)"));
        assert!(is_size_error("HostError: Error(Contract, #8)"));
        assert!(!is_size_error("HostError: Error(Contract, #11)"));
    }
}
