use crate::hyper::Session;
use arbitrary::Arbitrary;
use eyre::Context;
use eyre::Result;
use facet::Facet;
use figue::{self as args};
use std::io;
use std::io::BufRead;
use std::io::IsTerminal;
use std::io::Write;

/// Open a backup in a read-only session.
#[derive(Facet, Arbitrary, Debug, PartialEq)]
pub struct OpenArgs {
    /// Path to the `SynologyHyperBackup.bkpi` file.
    #[facet(args::positional)]
    pub bkpi_path: String,
}

impl OpenArgs {
    /// # Errors
    ///
    /// This function will return an error if the backup cannot be opened or if
    /// interactive I/O fails.
    #[expect(clippy::unused_async)]
    pub async fn invoke(self) -> Result<()> {
        let mut session = Session::open(&self.bkpi_path)?;
        let stdin = io::stdin();
        let stdout = io::stdout();
        let interactive = stdin.is_terminal() && stdout.is_terminal();
        let mut reader = stdin.lock();
        let mut writer = stdout.lock();

        if interactive {
            writeln!(
                writer,
                "Opened backup: {}",
                session.archive().backup_root().display()
            )?;
            writeln!(writer, "Type 'help' for commands.")?;
        }

        let mut line = String::new();
        loop {
            if interactive {
                write!(writer, "hyper> ")?;
                writer.flush()?;
            }

            line.clear();
            let bytes_read = reader
                .read_line(&mut line)
                .wrap_err("Failed to read session input")?;
            if bytes_read == 0 {
                break;
            }

            let response = session.run_line(&line)?;
            if !response.output.is_empty() {
                writeln!(writer, "{}", response.output)?;
            }

            if response.should_exit {
                break;
            }
        }

        Ok(())
    }
}
