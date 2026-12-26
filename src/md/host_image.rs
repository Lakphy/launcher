//! Host image loads use GPUI's background asset executor and a bounded
//! connection-specific cache. A host path never becomes an OS image source.
use gpui::{App, Asset, ImageCacheError, RenderImage, Window};
use launcher_client::{DaemonClient, WorkspaceClient, WorkspaceOperation, WorkspaceResult};
use std::cell::RefCell;
use std::collections::VecDeque;
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;
use uuid::Uuid;

#[derive(Clone)]
pub(crate) struct HostImages {
    client: DaemonClient,
    generation: Uuid,
    cached: Rc<RefCell<VecDeque<Source>>>,
}
#[derive(Clone)]
pub(crate) struct ImageScope {
    images: HostImages,
    root: PathBuf,
    base: Option<PathBuf>,
}

#[derive(Clone)]
struct Source {
    generation: Uuid,
    client: DaemonClient,
    root: PathBuf,
    base: Option<PathBuf>,
    path: PathBuf,
}

impl Hash for Source {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.generation.hash(state);
        self.root.hash(state);
        self.base.hash(state);
        self.path.hash(state);
    }
}

struct HostImage;
impl Asset for HostImage {
    type Source = Source;
    type Output = Result<Arc<RenderImage>, ImageCacheError>;
    fn load(source: Source, cx: &mut App) -> impl Future<Output = Self::Output> + Send + 'static {
        let renderer = cx.svg_renderer();
        async move {
            let operation = WorkspaceOperation::ResolveResource {
                root: source.root,
                base: source.base,
                path: source.path,
                image: true,
            };
            let result = WorkspaceClient::new(source.client).request(operation)?;
            let WorkspaceResult::Resource {
                image_data_url: Some(data),
                ..
            } = result
            else {
                return Err(anyhow::anyhow!("Host image unavailable").into());
            };
            let image = super::render::decode_data_url(&data)
                .ok_or_else(|| anyhow::anyhow!("Invalid image"))?;
            Ok(image.to_image_data(renderer)?)
        }
    }
}

impl HostImages {
    pub(crate) fn new(client: DaemonClient) -> Self {
        Self {
            client,
            generation: Uuid::new_v4(),
            cached: Rc::default(),
        }
    }
    pub(crate) fn reconnect(&mut self, client: &DaemonClient, cx: &mut App) -> bool {
        if self.client.same_connection(client) {
            return false;
        }
        self.clear(cx);
        *self = Self::new(client.clone());
        true
    }
    pub(crate) fn clear(&self, cx: &mut App) {
        for source in self.cached.borrow_mut().drain(..) {
            cx.remove_asset::<HostImage>(&source);
        }
    }

    pub(crate) fn scope(&self, root: &Path, base: Option<PathBuf>) -> ImageScope {
        ImageScope {
            images: self.clone(),
            root: root.to_owned(),
            base,
        }
    }
}

impl ImageScope {
    pub(crate) fn source(&self, path: PathBuf) -> gpui::ImageSource {
        let source = Source {
            generation: self.images.generation,
            client: self.images.client.clone(),
            root: self.root.clone(),
            base: self.base.clone(),
            path,
        };
        let cache = self.images.cached.clone();
        gpui::ImageSource::from(move |window: &mut Window, cx: &mut App| {
            if source.client.is_disconnected() {
                return Some(Err(anyhow::anyhow!("Host disconnected").into()));
            }
            if !cache.borrow().iter().any(|item| {
                item.generation == source.generation
                    && item.path == source.path
                    && item.base == source.base
                    && item.root == source.root
            }) {
                let mut cache = cache.borrow_mut();
                if cache.len() >= 64
                    && let Some(old) = cache.pop_front()
                {
                    cx.remove_asset::<HostImage>(&old);
                }
                cache.push_back(source.clone());
            }
            window.use_asset::<HostImage>(&source, cx)
        })
    }
}
