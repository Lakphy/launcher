//! Directory listings belong to the applied server connection. The page and
//! workspace overview share a cache, including its in-flight requests.
use super::*;
use crate::query::FetchToken;
use launcher_client::{Command, DaemonClient, ResponsePayload, profiles::ServerKey};

type Listing = Result<Vec<TerminalInfo>, String>;

pub(in crate::app) struct DirectoryTerminals {
    source: server::Connection,
    listings: Listings,
}

struct Listings {
    cache: QueryCache<PathBuf, Listing>,
    visible: Option<(PathBuf, Arc<Listing>)>,
}

pub(in crate::app) struct TerminalListingRequest {
    source: server::Connection,
    cwd: PathBuf,
    token: FetchToken<PathBuf>,
}

impl Listings {
    fn new() -> Self {
        Self {
            cache: QueryCache::new(4),
            visible: None,
        }
    }

    fn begin(&mut self, cwd: &PathBuf) -> Option<FetchToken<PathBuf>> {
        match self.cache.read(cwd) {
            Query::Ready(result) => {
                if !self
                    .visible
                    .as_ref()
                    .is_some_and(|(_, prior)| Arc::ptr_eq(prior, &result))
                {
                    self.visible = Some((cwd.clone(), result));
                }
                None
            }
            Query::Pending => None,
            Query::Missing(token) => Some(token),
        }
    }

    fn finish(&mut self, cwd: PathBuf, token: FetchToken<PathBuf>, result: Listing) -> bool {
        if !self.cache.fulfill(token, result) {
            return false;
        }
        self.visible = self.cache.peek(&cwd).map(|snapshot| (cwd, snapshot));
        true
    }

    /// During a refresh keep showing the previous listing for this directory.
    fn snapshot(&self, cwd: &PathBuf) -> Option<Arc<Listing>> {
        self.cache.peek(cwd).or_else(|| {
            self.visible
                .as_ref()
                .filter(|(path, _)| path == cwd)
                .map(|(_, snapshot)| Arc::clone(snapshot))
        })
    }

    fn clear(&mut self) {
        self.cache.clear();
        self.visible = None;
    }
}

impl DirectoryTerminals {
    pub(in crate::app) fn new(key: ServerKey, client: &DaemonClient) -> Self {
        Self {
            source: server::Connection {
                key,
                client: client.clone(),
            },
            listings: Listings::new(),
        }
    }

    pub(in crate::app) fn reconnect(&mut self, client: &DaemonClient) {
        self.source.client = client.clone();
        self.clear();
    }

    pub(in crate::app) fn clear(&mut self) {
        self.listings.clear();
    }

    pub(in crate::app) fn invalidate(&mut self, view: &TerminalView) {
        if self.source.key() == view.server_key() {
            self.listings
                .cache
                .invalidate(&view.working_directory().to_owned());
        }
    }

    pub(in crate::app) fn invalidate_path(&mut self, cwd: &PathBuf) {
        self.listings.cache.invalidate(cwd);
    }

    pub(in crate::app) fn is_loading(&self, cwd: &PathBuf) -> bool {
        self.listings.cache.is_loading(cwd)
    }

    pub(in crate::app) fn snapshot(&self, cwd: &PathBuf) -> Option<Arc<Listing>> {
        self.listings.snapshot(cwd)
    }

    pub(in crate::app) fn begin(&mut self, cwd: PathBuf) -> Option<TerminalListingRequest> {
        if self.source.client.is_disconnected() {
            return None;
        }
        let token = self.listings.begin(&cwd)?;
        Some(TerminalListingRequest {
            source: self.source.clone(),
            cwd,
            token,
        })
    }
}

fn supports_terminal_v2(client: &DaemonClient) -> bool {
    client
        .daemon_info()
        .capabilities
        .iter()
        .any(|cap| cap == "terminalV2")
}

impl TerminalListingRequest {
    pub(in crate::app) fn fetch(&self) -> Listing {
        if !supports_terminal_v2(&self.source.client) {
            return Err(tr!("right_panel.terminal_unsupported"));
        }
        match self.source.client.request(
            Uuid::nil(),
            Uuid::nil(),
            Command::ListTerminals {
                cwd: self.cwd.clone(),
            },
        ) {
            Ok(ResponsePayload::TerminalList { terminals }) => Ok(terminals),
            Err(error) => Err(error.to_string()),
            _ => Err(tr!("terminal.transport_failed")),
        }
    }
}

impl server::ServerContext {
    pub(in crate::app) fn terminal_attachment(
        &self,
        source: &server::Connection,
        info: &TerminalInfo,
    ) -> Option<TerminalTarget> {
        self.accepts(source).then(|| {
            TerminalTarget::attach(
                TerminalId::from_info(source.key(), info),
                self.daemon.clone(),
                source.client.clone(),
            )
        })
    }

    pub(in crate::app) fn finish_terminal_listing(
        &mut self,
        request: TerminalListingRequest,
        result: Listing,
    ) -> bool {
        let TerminalListingRequest { source, cwd, token } = request;
        // A token's generation is local to its cache. Even abandon() could
        // cancel another host's request if keys and generations collide.
        if self.key() != source.key()
            || !self
                .directory_terminals
                .source
                .client
                .same_connection(&source.client)
        {
            return false;
        }
        if !self.accepts(&source) {
            self.directory_terminals.listings.cache.abandon(token);
            return false;
        }
        self.directory_terminals.listings.finish(cwd, token, result)
    }
}

impl Launcher {
    pub(in crate::app) fn supports_terminal_v2(&self) -> bool {
        supports_terminal_v2(&self.server.directory_terminals.source.client)
    }

    pub(in crate::app) fn invalidate_revealed_workspace_terminals(&mut self) {
        if let Some(path) = self.selected_workspace_path().map(Path::to_owned)
            && !self.server.directory_terminals.is_loading(&path)
        {
            self.server.directory_terminals.invalidate_path(&path);
        }
    }

    pub(in crate::app) fn request_directory_terminals(
        &mut self,
        cwd: PathBuf,
        cx: &mut Context<Self>,
    ) {
        if self.supports_terminal_v2()
            && let Some(request) = self.server.directory_terminals.begin(cwd)
        {
            self.spawn_directory_terminals_fetch(request, cx);
        }
    }

    pub(in crate::app) fn refresh_terminal_page_directory(
        &mut self,
        source: &server::Connection,
        cwd: PathBuf,
        cx: &mut Context<Self>,
    ) {
        if !self.server.accepts(source) || self.server.directory_terminals.is_loading(&cwd) {
            return;
        }
        self.server.directory_terminals.invalidate_path(&cwd);
        if let Some(request) = self.server.directory_terminals.begin(cwd) {
            self.spawn_directory_terminals_fetch(request, cx);
            cx.notify();
        }
    }

    fn spawn_directory_terminals_fetch(
        &self,
        request: TerminalListingRequest,
        cx: &mut Context<Self>,
    ) {
        cx.spawn(async move |weak, cx| {
            let (request, result) = cx
                .background_executor()
                .spawn(async move {
                    let result = request.fetch();
                    (request, result)
                })
                .await;
            let _ = weak.update(cx, |this, cx| {
                if this.server.finish_terminal_listing(request, result) {
                    cx.notify();
                }
            });
        })
        .detach();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn directory_snapshot_and_refresh_stay_on_their_host_and_connection() {
        let mut a = Listings::new();
        let mut b = Listings::new();
        let path = PathBuf::from("workspace");
        let first = a.begin(&path).unwrap();
        let other = b.begin(&path).unwrap();
        assert!(a.finish(path.clone(), first, Ok(Vec::new())));
        assert!(b.snapshot(&path).is_none());

        a.cache.invalidate(&path);
        let stale = a.begin(&path).unwrap();
        assert!(a.snapshot(&path).unwrap().is_ok());
        assert!(a.snapshot(&PathBuf::from("elsewhere")).is_none());

        // A reconnect clears this host's stale snapshot and pending token.
        a.clear();
        assert!(a.snapshot(&path).is_none());
        let fresh = a.begin(&path).unwrap();
        assert!(!a.finish(path.clone(), stale, Err("stale".into())));
        assert!(b.finish(path.clone(), other, Err("other".into())));
        assert!(a.finish(path.clone(), fresh, Ok(Vec::new())));
        assert!(a.snapshot(&path).unwrap().is_ok());
        assert_eq!(
            b.snapshot(&path).unwrap().as_ref().as_ref().unwrap_err(),
            "other"
        );
    }
}
