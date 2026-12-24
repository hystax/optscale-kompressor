//! Reading the payload a command operates on.

use std::io::Read;
use std::path::Path;

use crate::error::CliError;

/// Read `path`, or standard input when it is absent or `-`, refusing more
/// than `limit` bytes.
///
/// The limit is `server.max_body_bytes` from the loaded configuration: the
/// bound the HTTP API puts on the same payload, so the CLI refuses what the
/// server would rather than buffering a file of any size whole. The read
/// stops one byte past the limit, so an oversized input never sits in memory.
///
/// Payloads are read as UTF-8 with invalid sequences replaced rather than
/// rejected. Tool output is whatever the tool wrote, and a captured terminal
/// carries lone bytes from interrupted escape sequences fairly often; refusing
/// the payload would make the CLI useless on exactly the captures worth
/// inspecting, and the engine's own contract is in characters.
pub(crate) fn read_input(path: Option<&str>, limit: usize) -> Result<String, CliError> {
    let mut buffer = Vec::new();
    let take = (limit as u64).saturating_add(1);
    let (what, read) = match path {
        None | Some("-") => (
            "standard input".to_string(),
            std::io::stdin().take(take).read_to_end(&mut buffer),
        ),
        Some(path) => (
            path.to_string(),
            std::fs::File::open(Path::new(path))
                .and_then(|file| file.take(take).read_to_end(&mut buffer)),
        ),
    };
    read.map_err(|e| CliError::runtime(&format!("reading {what}"), e))?;
    if buffer.len() > limit {
        return Err(CliError::Usage(format!(
            "{what} is larger than server.max_body_bytes ({limit} bytes); raise it in the \
             configuration to compress a larger payload"
        )));
    }
    Ok(String::from_utf8_lossy(&buffer).into_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_input_at_the_limit_is_read_and_one_byte_more_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("payload");
        std::fs::write(&path, "x".repeat(10)).unwrap();
        let path = path.to_str().unwrap();
        assert_eq!(read_input(Some(path), 10).unwrap().len(), 10);
        let error = read_input(Some(path), 9).unwrap_err();
        assert!(matches!(error, CliError::Usage(_)), "{error:?}");
        assert!(format!("{error:?}").contains("max_body_bytes"));
    }
}
