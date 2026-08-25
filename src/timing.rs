//! Removable timing instrumentation, for the thesis Evaluation chapter.

use anyhow::Result;
use std::future::Future;

#[cfg(feature = "timing")]
pub async fn timed<T>(
    operation: &str,
    bytes: u64,
    future: impl Future<Output = Result<T>>,
) -> Result<T> {
    let started = std::time::Instant::now();
    let result = future.await;
    sink::record(operation, bytes, started.elapsed(), result.is_ok());
    result
}

#[cfg(not(feature = "timing"))]
pub async fn timed<T>(
    _operation: &str,
    _bytes: u64,
    future: impl Future<Output = Result<T>>,
) -> Result<T> {
    future.await
}

#[cfg(feature = "timing")]
pub async fn timed_sized<T>(
    operation: &str,
    future: impl Future<Output = Result<T>>,
    size_of: impl FnOnce(&T) -> u64,
) -> Result<T> {
    let started = std::time::Instant::now();
    let result = future.await;
    let elapsed = started.elapsed();
    sink::record(
        operation,
        result.as_ref().map_or(0, size_of),
        elapsed,
        result.is_ok(),
    );
    result
}

#[cfg(not(feature = "timing"))]
pub async fn timed_sized<T>(
    _operation: &str,
    future: impl Future<Output = Result<T>>,
    _size_of: impl FnOnce(&T) -> u64,
) -> Result<T> {
    future.await
}

#[cfg(feature = "timing")]
mod sink {
    use anyhow::{Context, Result};
    use std::io::Write;
    use std::path::{Path, PathBuf};
    use std::time::{Duration, SystemTime, UNIX_EPOCH};

    const HEADER: &str = "timestamp,operation,bytes,duration_ms,success";

    #[cfg(test)]
    static PATH_OVERRIDE: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();

    #[cfg(test)]
    pub fn use_path_for_tests(path: PathBuf) {
        let _ = PATH_OVERRIDE.set(path);
    }

    #[cfg(test)]
    #[allow(clippy::unnecessary_wraps)]
    fn timings_path() -> Result<PathBuf> {
        Ok(PATH_OVERRIDE
            .get_or_init(|| std::env::temp_dir().join("wfs_test_timings.csv"))
            .clone())
    }

    #[cfg(not(test))]
    fn timings_path() -> Result<PathBuf> {
        let home = std::env::var("HOME").context("HOME environment variable is not set")?;
        Ok(PathBuf::from(home)
            .join(".wfs")
            .join("logs")
            .join("timings.csv"))
    }
    
    pub fn record(operation: &str, bytes: u64, duration: Duration, success: bool) {
        if let Err(err) = try_record(operation, bytes, duration, success) {
            eprintln!("[timing] could not record '{operation}': {err:#}");
        }
    }

    fn try_record(operation: &str, bytes: u64, duration: Duration, success: bool) -> Result<()> {
        let timestamp_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .context("system clock is set before the unix epoch")?
            .as_millis();
        let row = format_row(timestamp_ms, operation, bytes, duration, success);
        append_row(&timings_path()?, &row)
    }

    fn format_row(
        timestamp_ms: u128,
        operation: &str,
        bytes: u64,
        duration: Duration,
        success: bool,
    ) -> String {
        format!(
            "{timestamp_ms},{operation},{bytes},{},{success}",
            duration.as_millis()
        )
    }

    fn append_row(path: &Path, row: &str) -> Result<()> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)
                .with_context(|| format!("failed to create directory {}", dir.display()))?;
        }

        match std::fs::OpenOptions::new()
            .create_new(true)
            .append(true)
            .open(path)
        {
            Ok(mut file) => {
                return file
                    .write_all(format!("{HEADER}\n{row}\n").as_bytes())
                    .with_context(|| format!("failed to write header to {}", path.display()));
            }
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(err) => {
                return Err(err).with_context(|| format!("failed to create {}", path.display()));
            }
        }

        let mut file = std::fs::OpenOptions::new()
            .append(true)
            .open(path)
            .with_context(|| format!("failed to open {}", path.display()))?;
        file.write_all(format!("{row}\n").as_bytes())
            .with_context(|| format!("failed to write row to {}", path.display()))
    }

    #[cfg(test)]
    mod tests {
        use super::{HEADER, append_row, format_row};
        use std::time::Duration;

        #[test]
        fn row_has_the_columns_the_header_promises() {
            let row = format_row(1_700_000_000_000, "store", 4096, Duration::from_millis(1234), true);

            assert_eq!(row, "1700000000000,store,4096,1234,true");
            assert_eq!(
                row.split(',').count(),
                HEADER.split(',').count(),
                "row and header disagree on column count"
            );
        }

        #[test]
        fn failed_operations_are_recorded_not_dropped() {
            let row = format_row(1, "store", 0, Duration::from_millis(180_123), false);
            assert!(row.ends_with(",180123,false"), "got: {row}");
        }

        #[test]
        fn header_is_written_once_then_rows_append() {
            let dir = std::env::temp_dir().join("wfs_test_timing_append");
            std::fs::create_dir_all(&dir).unwrap();
            let path = dir.join("timings.csv");
            let _ = std::fs::remove_file(&path);

            append_row(&path, "1,store,10,5,true").unwrap();
            append_row(&path, "2,extend,0,7,true").unwrap();

            let contents = std::fs::read_to_string(&path).unwrap();
            let lines: Vec<&str> = contents.lines().collect();
            assert_eq!(
                lines,
                vec![HEADER, "1,store,10,5,true", "2,extend,0,7,true"]
            );

            std::fs::remove_dir_all(&dir).unwrap();
        }

        #[test]
        fn concurrent_writers_produce_exactly_one_header() {
            let dir = std::env::temp_dir().join("wfs_test_timing_concurrent");
            std::fs::create_dir_all(&dir).unwrap();
            let path = dir.join("timings.csv");
            let _ = std::fs::remove_file(&path);

            let writers: Vec<_> = (0..8)
                .map(|i| {
                    let path = path.clone();
                    std::thread::spawn(move || append_row(&path, &format!("{i},store,1,1,true")))
                })
                .collect();
            for writer in writers {
                writer.join().unwrap().unwrap();
            }

            let contents = std::fs::read_to_string(&path).unwrap();
            let lines: Vec<&str> = contents.lines().collect();

            assert_eq!(
                lines.iter().filter(|line| **line == HEADER).count(),
                1,
                "expected exactly one header in:\n{contents}"
            );
            let expected_fields = HEADER.split(',').count();
            for line in &lines {
                assert_eq!(
                    line.split(',').count(),
                    expected_fields,
                    "malformed line {line:?} in:\n{contents}"
                );
            }
            assert_eq!(lines.len(), 9, "8 rows + 1 header, got:\n{contents}");

            std::fs::remove_dir_all(&dir).unwrap();
        }

        #[test]
        fn missing_parent_directory_is_created_rather_than_failing() {
            let dir = std::env::temp_dir().join("wfs_test_timing_mkdir");
            let _ = std::fs::remove_dir_all(&dir);
            let path = dir.join("nested").join("timings.csv");

            append_row(&path, "1,store,10,5,true").unwrap();

            assert!(path.exists());
            std::fs::remove_dir_all(&dir).unwrap();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{timed, timed_sized};
    fn redirect_output() {
        #[cfg(feature = "timing")]
        super::sink::use_path_for_tests(
            std::env::temp_dir().join("wfs_test_timing_passthrough.csv"),
        );
    }

    #[tokio::test]
    async fn timed_returns_the_inner_futures_value_unchanged() {
        redirect_output();

        let value = timed("test_success", 64, async { Ok(99) }).await.unwrap();

        assert_eq!(value, 99);
    }

    #[tokio::test]
    async fn timed_sized_returns_the_inner_futures_value_unchanged() {
        redirect_output();

        let value = timed_sized(
            "test_sized_success",
            async { Ok(vec![1_u8, 2, 3, 4]) },
            |bytes: &Vec<u8>| bytes.len() as u64,
        )
        .await
        .unwrap();

        assert_eq!(value, vec![1, 2, 3, 4]);
    }

    #[tokio::test]
    async fn timed_sized_propagates_the_inner_futures_error_unchanged() {
        redirect_output();

        let err = timed_sized(
            "test_sized_failure",
            async { anyhow::bail!("read failed") as anyhow::Result<Vec<u8>> },
            |_: &Vec<u8>| unreachable!("size_of must not run on failure"),
        )
        .await
        .unwrap_err();

        assert_eq!(err.to_string(), "read failed");
    }

    #[tokio::test]
    async fn timed_propagates_the_inner_futures_error_unchanged() {
        redirect_output();

        let err = timed("test_failure", 0, async {
            anyhow::bail!("inner failure") as anyhow::Result<()>
        })
        .await
        .unwrap_err();

        assert_eq!(err.to_string(), "inner failure");
    }
}
