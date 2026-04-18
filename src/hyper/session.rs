use crate::hyper::BackupArchive;
use crate::hyper::BackupStatus;
use crate::hyper::VirtualPath;
use eyre::Result;
use eyre::bail;
use std::path::Path;
use std::path::PathBuf;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Session {
    archive: BackupArchive,
    cwd: VirtualPath,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SessionResponse {
    pub output: String,
    pub should_exit: bool,
}

impl Session {
    /// # Errors
    ///
    /// This function will return an error if the backup cannot be opened.
    pub fn open<P: AsRef<Path>>(bkpi_path: P) -> Result<Self> {
        Ok(Self {
            archive: BackupArchive::open(bkpi_path)?,
            cwd: VirtualPath::default(),
        })
    }

    #[must_use]
    pub fn archive(&self) -> &BackupArchive {
        &self.archive
    }

    #[must_use]
    pub fn cwd(&self) -> &VirtualPath {
        &self.cwd
    }

    /// # Errors
    ///
    /// This function will return an error if reading backup metadata fails.
    pub fn status(&self) -> Result<BackupStatus> {
        self.archive.status()
    }

    /// # Errors
    ///
    /// This function will return an error if a command needs backup metadata and
    /// that metadata cannot be read.
    pub fn run_line(&mut self, line: &str) -> Result<SessionResponse> {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            return Ok(SessionResponse::default());
        }

        let tokens = tokenize_command_line(trimmed)?;
        if tokens.is_empty() {
            return Ok(SessionResponse::default());
        }
        let command = tokens[0].as_str();
        let args = &tokens[1..];

        match command {
            "help" => Ok(SessionResponse {
                output: help_text(),
                should_exit: false,
            }),
            "status" => Ok(SessionResponse {
                output: self.status()?.render(),
                should_exit: false,
            }),
            "pwd" => Ok(SessionResponse {
                output: self.cwd.render(),
                should_exit: false,
            }),
            "ls" => Ok(SessionResponse {
                output: self.render_ls(args.first().map(String::as_str))?,
                should_exit: false,
            }),
            "cd" => {
                let Some(path) = args.first() else {
                    bail!("cd requires a path argument");
                };
                self.cd(path)?;
                Ok(SessionResponse::default())
            }
            "copy" => {
                if args.len() != 2 {
                    bail!("copy requires a source path and a destination path");
                }
                let destination = self.copy(&args[0], &args[1])?;
                Ok(SessionResponse {
                    output: format!(
                        "Copied {} to {}",
                        self.cwd.resolve(&args[0])?.render(),
                        destination.display()
                    ),
                    should_exit: false,
                })
            }
            "exit" | "quit" => Ok(SessionResponse {
                output: "Goodbye.".to_string(),
                should_exit: true,
            }),
            _ => Ok(SessionResponse {
                output: format!(
                    "Unknown command: {trimmed}\nType 'help' to list available commands."
                ),
                should_exit: false,
            }),
        }
    }

    fn cd(&mut self, path: &str) -> Result<()> {
        let target = self.cwd.resolve(path)?;
        self.archive.list_directory(&target)?;
        self.cwd = target;
        Ok(())
    }

    fn render_ls(&self, path: Option<&str>) -> Result<String> {
        let target = match path {
            Some(path) if !path.trim().is_empty() => self.cwd.resolve(path)?,
            _ => self.cwd.clone(),
        };

        let entries = self.archive.list_directory(&target)?;
        if entries.is_empty() {
            return Ok("<empty>".to_string());
        }

        let lines = entries
            .into_iter()
            .map(|entry| entry.render())
            .collect::<Vec<_>>();
        Ok(lines.join("\n"))
    }

    fn copy(&self, source: &str, destination: &str) -> Result<PathBuf> {
        let source_path = self.cwd.resolve(source)?;
        self.archive
            .copy_virtual_file(&source_path, PathBuf::from(destination))
    }
}

fn help_text() -> String {
    [
        "Available commands:",
        "  help    Show this help text",
        "  status  Show backup metadata summary",
        "  pwd     Print the current virtual path",
        "  ls      List the current virtual directory",
        "  cd      Change the current virtual directory",
        "  copy    Copy a file from the backup to a destination path",
        "  exit    Exit the session",
        "  quit    Exit the session",
    ]
    .join("\n")
}

fn tokenize_command_line(line: &str) -> Result<Vec<String>> {
    let mut tokens = Vec::new();
    let mut current = String::new();
    let mut in_quotes = false;

    for character in line.chars() {
        match character {
            '"' => in_quotes = !in_quotes,
            character if character.is_whitespace() && !in_quotes => {
                if !current.is_empty() {
                    tokens.push(std::mem::take(&mut current));
                }
            }
            _ => current.push(character),
        }
    }

    if in_quotes {
        bail!("Unterminated quoted string")
    }

    if !current.is_empty() {
        tokens.push(current);
    }

    Ok(tokens)
}
