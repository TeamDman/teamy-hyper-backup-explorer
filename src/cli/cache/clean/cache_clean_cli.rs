use arbitrary::Arbitrary;
use eyre::Result;
use facet::Facet;

/// Delete the cache files.
#[derive(Facet, Arbitrary, Debug, PartialEq)]
pub struct CacheCleanArgs;

impl CacheCleanArgs {
    /// # Errors
    ///
    /// This function will return an error if removing cache files fails.
    #[expect(clippy::unused_async)]
    pub async fn invoke(self) -> Result<()> {
        crate::paths::clean_cache()?;
        Ok(())
    }
}
