use crate::hyper::BackupArchive;
use arbitrary::Arbitrary;
use eyre::Result;
use facet::Facet;
use figue::{self as args};

/// Open a backup in the native UI.
#[derive(Facet, Arbitrary, Debug, PartialEq)]
pub struct UiArgs {
    // ui[impl command.surface.ui]
    // ui[impl command.surface.ui.bkpi-path]
    /// Path to the `SynologyHyperBackup.bkpi` file.
    #[facet(args::positional)]
    #[arbitrary(default)]
    pub bkpi_path: Option<String>,
}

impl UiArgs {
    /// # Errors
    ///
    /// This function will return an error if the backup cannot be opened or if
    /// the native UI fails to start.
    pub fn invoke(self) -> Result<()> {
        let archive = self
            .bkpi_path
            .as_deref()
            .map(BackupArchive::open)
            .transpose()?;
        tokio::task::block_in_place(move || crate::ui::run_ui(archive))
    }
}
