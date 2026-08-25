use anyhow::{Context, Result, bail};
use serde::Deserialize;
use std::future::Future;
use std::time::Duration;
use tokio::process::Command;
use walrus_rs::WalrusClient;

async fn with_timeout<T>(
    label: &str,
    timeout_secs: u64,
    future: impl Future<Output = Result<T>>,
) -> Result<T> {
    match tokio::time::timeout(Duration::from_secs(timeout_secs), future).await {
        Ok(result) => result,
        Err(_elapsed) => bail!(
            "{label} timed out after {timeout_secs}s (raise network_timeout_secs in ~/.wfs/config.toml if this is expected)"
        ),
    }
}

#[derive(Debug, Clone)]
pub struct StoreOutcome {
    pub blob_id: String,
    pub object_id: Option<String>,
    pub end_epoch: u64,
    #[allow(dead_code)]
    pub newly_created: bool,
}

pub async fn store(
    bytes: Vec<u8>,
    publisher_url: &str,
    aggregator_url: &str,
    epochs: u64,
    timeout_secs: u64,
) -> Result<StoreOutcome> {
    let result = with_timeout("walrus store", timeout_secs, async {
        let client = WalrusClient::new(aggregator_url, publisher_url)
            .context("failed to build walrus client")?;

        client
            .store_blob(bytes, Some(epochs), Some(true), None, None)
            .await
            .context("failed to store blob on walrus")
    })
    .await?;

    if let Some(newly_created) = result.newly_created {
        Ok(StoreOutcome {
            blob_id: newly_created.blob_object.blob_id,
            object_id: Some(newly_created.blob_object.id),
            end_epoch: newly_created.blob_object.storage.end_epoch,
            newly_created: true,
        })
    } else if let Some(already_certified) = result.already_certified {
        Ok(StoreOutcome {
            blob_id: already_certified.blob_id,
            object_id: None,
            end_epoch: already_certified.end_epoch,
            newly_created: false,
        })
    } else {
        bail!("walrus publisher returned no blob id")
    }
}

pub async fn fetch(
    blob_id: &str,
    publisher_url: &str,
    aggregator_url: &str,
    timeout_secs: u64,
) -> Result<Vec<u8>> {
    with_timeout("walrus fetch", timeout_secs, async {
        let client = WalrusClient::new(aggregator_url, publisher_url)
            .context("failed to build walrus client")?;

        client
            .read_blob_by_id(blob_id)
            .await
            .context("failed to fetch blob from walrus")
    })
    .await
}

fn interpret_output(args: &[&str], status_success: bool, stdout: Vec<u8>, stderr: &[u8]) -> Result<String> {
    if !status_success {
        bail!(
            "`walrus {}` failed: {}",
            args.join(" "),
            String::from_utf8_lossy(stderr).trim()
        );
    }
    String::from_utf8(stdout)
        .with_context(|| format!("`walrus {}` produced non-UTF-8 output", args.join(" ")))
}

async fn run_cli(args: &[&str], timeout_secs: u64) -> Result<String> {
    let label = format!("`walrus {}`", args.join(" "));
    with_timeout(&label, timeout_secs, async {
        let output = Command::new("walrus")
            .args(args)
            .kill_on_drop(true)
            .output()
            .await
            .with_context(|| format!("failed to run `walrus {}`", args.join(" ")))?;

        interpret_output(args, output.status.success(), output.stdout, &output.stderr)
    })
    .await
}

pub async fn delete(blob_id: &str, timeout_secs: u64) -> Result<()> {
    run_cli(&["delete", "--blob-ids", blob_id, "--yes", "--json"], timeout_secs).await?;
    Ok(())
}

pub async fn extend(object_id: &str, epochs: u64, timeout_secs: u64) -> Result<()> {
    let epochs = epochs.to_string();
    run_cli(
        &[
            "extend",
            "--blob-obj-id",
            object_id,
            "--epochs-extended",
            &epochs,
            "--json",
        ],
        timeout_secs,
    )
    .await?;
    Ok(())
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct EpochInfo {
    current_epoch: u64,
}

fn parse_epoch_info(json: &str) -> Result<u64> {
    let info: EpochInfo =
        serde_json::from_str(json).context("failed to parse `walrus info epoch` output")?;
    Ok(info.current_epoch)
}

pub async fn current_epoch(timeout_secs: u64) -> Result<u64> {
    let stdout = run_cli(&["info", "epoch", "--json"], timeout_secs).await?;
    parse_epoch_info(&stdout)
}

#[cfg(test)]
mod tests {
    use super::{interpret_output, parse_epoch_info, with_timeout};

    #[tokio::test]
    async fn with_timeout_passes_through_a_future_that_finishes_in_time() {
        let result = with_timeout("test op", 60, async { Ok(7) }).await;
        assert_eq!(result.unwrap(), 7);
    }

    #[tokio::test]
    async fn with_timeout_gives_up_on_a_future_that_never_finishes() {
        let err = with_timeout("walrus store", 0, std::future::pending::<anyhow::Result<()>>())
            .await
            .unwrap_err();
        let message = err.to_string();
        assert!(message.contains("walrus store"), "got: {message}");
        assert!(message.contains("timed out"), "got: {message}");
        assert!(message.contains("network_timeout_secs"), "got: {message}");
    }

    #[test]
    fn default_network_timeout_clears_the_slowest_observed_store() {
        let default = crate::config::Config::default().network_timeout_secs;
        assert!(default >= 180, "default dropped to {default}s");
    }

    #[test]
    fn parses_epoch_from_json() {
        let epoch = parse_epoch_info(
            r#"{"currentEpoch": 470, "startOfCurrentEpoch": {"DateTime": "2026-07-25T16:25:10.121Z"}, "epochDuration": {"secs": 86400, "nanos": 0}, "maxEpochsAhead": 53}"#,
        )
        .unwrap();
        assert_eq!(epoch, 470);
    }

    #[test]
    fn rejects_malformed_epoch_json() {
        assert!(parse_epoch_info("not json").is_err());
    }

    #[test]
    fn rejects_epoch_json_missing_the_field() {
        assert!(parse_epoch_info(r#"{"somethingElse": 1}"#).is_err());
    }

    #[test]
    fn interpret_output_returns_stdout_on_success() {
        let result = interpret_output(&["info", "epoch"], true, b"hello".to_vec(), &[]);
        assert_eq!(result.unwrap(), "hello");
    }

    #[test]
    fn interpret_output_surfaces_stderr_on_failure() {
        let err = interpret_output(
            &["delete", "--blob-ids", "x"],
            false,
            Vec::new(),
            b"blob not found",
        )
        .unwrap_err();
        assert!(err.to_string().contains("blob not found"));
    }

    #[test]
    fn interpret_output_rejects_non_utf8_stdout() {
        let result = interpret_output(&["info"], true, vec![0xff, 0xfe], &[]);
        assert!(result.is_err());
    }
}
