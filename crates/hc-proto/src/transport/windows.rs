use super::{Backend, Connection, Error};
use std::{io, path::Path, time::Duration};
use tokio::net::windows::named_pipe::ClientOptions;

const PIPE_PREFIX: &[u8] = br"\\.\pipe\";
const ERROR_PIPE_BUSY: i32 = 231;

/// Opens an existing local Windows core named pipe directly without invoking
/// any launcher or restarting a stopped core.
pub(super) async fn connect_local(path: &Path) -> Result<Connection, Error> {
    let path_bytes = path.as_os_str().as_encoded_bytes();
    let pipe_name = path_bytes.get(PIPE_PREFIX.len()..).unwrap_or_default();
    if pipe_name.is_empty()
        || !path_bytes[..PIPE_PREFIX.len()].eq_ignore_ascii_case(PIPE_PREFIX)
        || pipe_name
            .iter()
            .any(|&byte| matches!(byte, 0 | b'\\' | b'/'))
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("expected a local Windows core pipe, got {}", path.display()),
        )
        .into());
    }
    let options = ClientOptions::new();
    let mut retries = 50;
    let pipe = loop {
        match options.open(path) {
            Ok(pipe) => break pipe,
            Err(e) if e.raw_os_error() == Some(ERROR_PIPE_BUSY) && retries > 0 => {
                retries -= 1;
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
            Err(e) => {
                let hint = match e.kind() {
                    io::ErrorKind::NotFound => "; start the intended hc core first",
                    io::ErrorKind::PermissionDenied => {
                        "; use the same account and elevation as the running core"
                    }
                    _ => "",
                };
                return Err(io::Error::new(
                    e.kind(),
                    format!("connect {}: {e}{hint}", path.display()),
                )
                .into());
            }
        }
    };
    let (read, write) = tokio::io::split(pipe);
    Ok(Connection {
        read: Box::pin(read),
        write: Box::pin(write),
        backend: Backend::Local,
    })
}
