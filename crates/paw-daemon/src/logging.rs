use std::io::{self, Write};

use anyhow::Result;
use paw_core::{Redactor, config::LogFormat};
use tracing_subscriber::EnvFilter;
use tracing_subscriber::fmt::MakeWriter;

/// Writer wrapper that scrubs registered secrets and common token prefixes before output.
#[derive(Clone)]
pub struct RedactingMakeWriter {
    redactor: Redactor,
}

pub struct RedactingWriter {
    redactor: Redactor,
    buf: Vec<u8>,
}

impl<'a> MakeWriter<'a> for RedactingMakeWriter {
    type Writer = RedactingWriter;

    fn make_writer(&'a self) -> Self::Writer {
        RedactingWriter {
            redactor: self.redactor.clone(),
            buf: Vec::with_capacity(256),
        }
    }
}

impl Write for RedactingWriter {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        self.buf.extend_from_slice(data);
        Ok(data.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        if !self.buf.is_empty() {
            let text = String::from_utf8_lossy(&self.buf);
            let scrubbed = self.redactor.redact(&text);
            let mut stderr = io::stderr().lock();
            stderr.write_all(scrubbed.as_bytes())?;
            stderr.flush()?;
            self.buf.clear();
        }
        Ok(())
    }
}

impl Drop for RedactingWriter {
    fn drop(&mut self) {
        let _ = self.flush();
    }
}

pub fn init(level: &str, format: LogFormat, redactor: Redactor) -> Result<()> {
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new(level));
    let writer = RedactingMakeWriter { redactor };

    match format {
        LogFormat::Pretty => {
            tracing_subscriber::fmt()
                .with_env_filter(filter)
                .with_writer(writer)
                .with_target(true)
                .try_init()
                .map_err(|err| anyhow::anyhow!("failed to initialize logger: {err}"))?;
        }
        LogFormat::Json => {
            tracing_subscriber::fmt()
                .json()
                .with_env_filter(filter)
                .with_writer(writer)
                .with_target(true)
                .try_init()
                .map_err(|err| anyhow::anyhow!("failed to initialize logger: {err}"))?;
        }
    }

    Ok(())
}
