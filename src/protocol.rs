use serde_json::Value;
use std::io::{self, BufRead, Write};

// A maximally sized UTF-8 source can require six bytes per byte in JSON.
// Keep framing bounded while allowing the Rust library's supported maximum.
const MAX_MESSAGE: usize = (16 << 20) * 6 + (1 << 20);

fn read_message(input: &mut impl BufRead) -> io::Result<Option<Result<Value, serde_json::Error>>> {
    let mut length = None;
    let mut header_bytes = 0usize;
    loop {
        let mut line = String::new();
        let count = std::io::Read::take(&mut *input, 8193).read_line(&mut line)?;
        if count == 0 && header_bytes == 0 {
            return Ok(None);
        }
        header_bytes += count;
        if count == 0 || header_bytes > 8192 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "invalid LSP header",
            ));
        }
        if line == "\r\n" || line == "\n" {
            break;
        }
        let (name, value) = line
            .split_once(':')
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "invalid LSP header"))?;
        if name.eq_ignore_ascii_case("Content-Length") {
            if length.is_some() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "duplicate Content-Length",
                ));
            }
            length = Some(value.trim().parse::<usize>().map_err(|_| {
                io::Error::new(io::ErrorKind::InvalidData, "invalid Content-Length")
            })?);
        }
    }
    let length = length.filter(|n| *n <= MAX_MESSAGE).ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            "missing or excessive Content-Length",
        )
    })?;
    let mut bytes = vec![0; length];
    input.read_exact(&mut bytes)?;
    Ok(Some(serde_json::from_slice(&bytes)))
}
fn write_message(output: &mut impl Write, message: &Value) -> io::Result<()> {
    let bytes = serde_json::to_vec(message)?;
    write!(output, "Content-Length: {}\r\n\r\n", bytes.len())?;
    output.write_all(&bytes)?;
    output.flush()
}
pub fn run(mut input: impl BufRead, mut output: impl Write) -> io::Result<bool> {
    let mut server = crate::server::Server::default();
    while let Some(message) = read_message(&mut input)? {
        let message = match message {
            Ok(message) => message,
            Err(_) => {
                write_message(
                    &mut output,
                    &serde_json::json!({"jsonrpc":"2.0","id":null,
                    "error":{"code":-32700,"message":"Parse error"}}),
                )?;
                continue;
            }
        };
        let (messages, exit) = server.handle(message);
        for message in messages {
            write_message(&mut output, &message)?;
        }
        if exit {
            break;
        }
    }
    Ok(server.is_shutdown())
}
