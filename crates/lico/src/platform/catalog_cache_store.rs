use anyhow::Result;
use lico_foundation::platform::file_security::ensure_private_dir;

pub use lico_catalog_convergence::CatalogCacheStore;

pub fn open_catalog_cache_store() -> Result<CatalogCacheStore> {
    let root = lico_foundation::platform::paths::portable_data_dir()?.join("catalog-cache");
    ensure_private_dir(&root)?;
    CatalogCacheStore::open(root)
}
