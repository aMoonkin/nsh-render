//! The domain-wide typed resource cache.

use std::{any::Any, collections::HashMap, sync::Arc};

use nsh_render_core::RenderError;

use crate::device::{WgpuContext, lock};

pub(crate) type ResourceKey = Arc<str>;
pub(crate) type SharedResource = Arc<dyn Any + Send + Sync>;
/// Resources are tagged with the device generation that created them: any
/// entry from an older generation is stale and rebuilt on next access.
pub(crate) type ResourceCache = HashMap<ResourceKey, (u64, SharedResource)>;

impl WgpuContext {
    /// Returns a domain-wide typed resource, creating it once on a scene worker.
    ///
    /// A key is the cache identity, valid for the context's device generation:
    /// after a device restart the next call rebuilds the resource on the new
    /// device instead of handing back one of the dead device. Reusing a key
    /// with a different Rust type is an error rather than a failed downcast
    /// or silent resource replacement.
    pub fn shared_resource<T: Any + Send + Sync>(
        &self,
        key: &'static str,
        create: impl FnOnce() -> Result<T, RenderError>,
    ) -> Result<Arc<T>, RenderError> {
        let cache_key = Arc::<str>::from(key);
        let mut resources = lock(&self.domain.inner.resources);
        if let Some((generation, resource)) = resources.get(&cache_key) {
            if *generation == self.generation {
                return resource.clone().downcast::<T>().map_err(|_| {
                    RenderError::invalid(format!("shared resource `{key}` changed type"))
                });
            }
            if *generation > self.generation {
                // A newer generation already rebuilt this key. This context is
                // stale and its worker is restarting; build an uncached
                // resource rather than evicting the newer generation's entry.
                return Ok(Arc::new(create()?));
            }
            // Stale entry from a superseded device: rebuild it below.
        }
        // Scene workers may wait here while another scene creates a pipeline;
        // no platform UI thread holds or waits for this lock.
        let resource = Arc::new(create()?);
        resources.insert(cache_key, (self.generation, resource.clone()));
        Ok(resource)
    }
}
