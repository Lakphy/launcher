use super::*;

impl Launcher {
    /// Intercept loopback navigation before either a webview or the system
    /// browser gets a chance to resolve it on the viewing device.
    pub(super) fn open_host_preview(&mut self, target: &str, cx: &mut Context<Self>) -> bool {
        let Ok(url) = url::Url::parse(target) else {
            return false;
        };
        if !crate::md::host::is_host_preview(&url) {
            return false;
        }
        let client = self.daemon.client();
        let origin = client.clone();
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move {
                    anyhow::ensure!(
                        url.username().is_empty() && url.password().is_none(),
                        "Invalid preview URL"
                    );
                    anyhow::ensure!(
                        client
                            .daemon_info()
                            .capabilities
                            .iter()
                            .any(|v| v == "servicePreview"),
                        "This host has no isolated preview site configured."
                    );
                    let result = launcher_client::WorkspaceClient::new(client).request(
                        launcher_client::WorkspaceOperation::OpenPreview { url: url.into() },
                    )?;
                    let launcher_client::WorkspaceResult::ServicePreview { url, .. } = result
                    else {
                        anyhow::bail!("Unexpected preview response")
                    };
                    let destination = url::Url::parse(&url)?;
                    anyhow::ensure!(
                        destination.scheme() == "https"
                            && destination.host().is_some()
                            && !crate::md::host::is_host_preview(&destination)
                            && destination.username().is_empty()
                            && destination.password().is_none(),
                        "Invalid preview origin"
                    );
                    Ok(url)
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                if !origin.same_connection(&this.daemon.client()) || origin.is_disconnected() {
                    return;
                }
                match result {
                    Ok(url) => cx.open_url(&url),
                    Err(error) => {
                        this.show_warning_toast(error.to_string());
                        cx.notify();
                    }
                }
            });
        })
        .detach();
        true
    }
}
