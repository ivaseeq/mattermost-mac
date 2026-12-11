use url::{Host, Origin, Url};

#[derive(Clone, PartialEq, Eq)]
pub struct WorkspaceAddress {
    url: Url,
    providers: Vec<Origin>,
}

impl WorkspaceAddress {
    pub fn parse(input: &str) -> Result<Self, &'static str> {
        let input = input.trim();
        if input.is_empty()
            || input.len() > 4096
            || input.chars().any(char::is_whitespace)
            || input.chars().any(char::is_control)
            || input.contains('\\')
            || input.starts_with('/')
        {
            return Err("Enter a workspace address such as https://chat.example.com.");
        }
        let candidate = if input.contains("://") {
            input.to_owned()
        } else {
            format!("https://{input}")
        };
        let mut url = Url::parse(&candidate).map_err(|_| "Enter a valid workspace address.")?;
        let authority = candidate
            .split_once("://")
            .map(|(_, rest)| rest)
            .unwrap_or("");
        if authority
            .split(['/', '?', '#'])
            .next()
            .is_some_and(|host| host.is_empty() || host.contains('@'))
            || url.port() == Some(0)
            || !has_host_without_credentials(&url)
            || url.query().is_some()
            || url.fragment().is_some()
        {
            return Err(
                "Enter the server address and installation path, without credentials, query or fragment.",
            );
        }
        match url.scheme() {
            "https" => {}
            "http" if is_loopback(&url) => {}
            _ => return Err("Use HTTPS. HTTP is available only for a local loopback server."),
        }
        // Preserve the installation path and its percent-encoding, including the trailing slash
        // needed for relative resources on servers mounted below a reverse-proxy prefix.
        if !url.path().ends_with('/') {
            let path = format!("{}/", url.path());
            url.set_path(&path);
        }
        Ok(Self {
            url,
            providers: Vec::new(),
        })
    }

    pub fn with_providers(mut self, addresses: Vec<String>) -> Result<Self, &'static str> {
        if addresses.len() > 8 {
            return Err("Enter up to eight identity provider origins.");
        }
        for input in addresses {
            let text = input.trim();
            if text.is_empty()
                || text.len() > 512
                || text.contains(['@', '\\'])
                || text.chars().any(|c| c.is_whitespace() || c.is_control())
            {
                return Err("Use an HTTPS origin such as https://login.example.com.");
            }
            let url =
                Url::parse(text).map_err(|_| "Enter a valid HTTPS identity provider origin.")?;
            if !safe_browser_url(&url)
                || url.port() == Some(0)
                || url.path() != "/"
                || url.query().is_some()
                || url.fragment().is_some()
            {
                return Err(
                    "Use an HTTPS identity provider origin without a path, query or fragment.",
                );
            }
            let origin = url.origin();
            if origin != self.url.origin() && !self.providers.contains(&origin) {
                self.providers.push(origin);
            }
        }
        self.providers.sort_by_key(Origin::ascii_serialization);
        Ok(self)
    }

    pub fn identity_providers(&self) -> Vec<String> {
        self.providers
            .iter()
            .map(Origin::ascii_serialization)
            .collect()
    }

    pub fn url(&self) -> &Url {
        &self.url
    }

    pub fn allows_document(&self, url: &Url) -> bool {
        matches!(url.scheme(), "https" | "http")
            && has_host_without_credentials(url)
            && (self.url.origin() == url.origin() || self.providers.contains(&url.origin()))
    }

    pub fn route(&self, url: &Url, frame: Frame, user_link: bool) -> Route {
        if self.allows_document(url) {
            return match frame {
                Frame::New if user_link => Route::InWorkspace,
                Frame::New => Route::Deny,
                _ => Route::Allow,
            };
        }

        if frame == Frame::Child {
            // Widgets can load HTTPS in subframes. Only an explicitly selected loopback
            // server may use HTTP, and only within its own origin.
            return match url.scheme() {
                "https" if has_host_without_credentials(url) => Route::Allow,
                "about" if url.as_str() == "about:blank" || url.as_str() == "about:srcdoc" => {
                    Route::Allow
                }
                "blob" | "data" => Route::Allow,
                _ => Route::Deny,
            };
        }

        if user_link && safe_browser_url(url) {
            Route::InBrowser
        } else {
            Route::Deny
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Frame {
    Main,
    Child,
    New,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(i32)]
pub enum Route {
    Deny = 0,
    Allow = 1,
    InWorkspace = 2,
    InBrowser = 3,
}

pub fn launcher_document(url: &Url) -> bool {
    launcher_document_for_platform(url, cfg!(target_os = "windows"))
}

fn launcher_document_for_platform(url: &Url, windows: bool) -> bool {
    let (scheme, host) = if windows {
        ("http", "tauri.localhost")
    } else {
        ("tauri", "localhost")
    };
    let app_origin = url.scheme() == scheme && url.host_str() == Some(host);
    app_origin
        && url.port().is_none()
        && has_host_without_credentials(url)
        && matches!(url.path(), "" | "/" | "/index.html")
        && url.query().is_none()
        && url.fragment().is_none()
}

fn has_host_without_credentials(url: &Url) -> bool {
    url.host().is_some() && url.username().is_empty() && url.password().is_none()
}

fn is_loopback(url: &Url) -> bool {
    match url.host() {
        Some(Host::Domain(name)) => name == "localhost",
        Some(Host::Ipv4(ip)) => ip.is_loopback(),
        Some(Host::Ipv6(ip)) => ip.is_loopback(),
        None => false,
    }
}

fn safe_browser_url(url: &Url) -> bool {
    url.scheme() == "https" && has_host_without_credentials(url)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_https_subpaths_and_only_loopback_http() {
        for (input, expected) in [
            (
                "  HTTPS://Chat.Example:443/team/chat  ",
                "https://chat.example/team/chat/",
            ),
            (
                "chat.example:8443/team/a%20b",
                "https://chat.example:8443/team/a%20b/",
            ),
            (
                "http://127.0.0.19:8080/work/",
                "http://127.0.0.19:8080/work/",
            ),
            ("http://[::1]:8080", "http://[::1]:8080/"),
            ("http://localhost:8080", "http://localhost:8080/"),
        ] {
            assert_eq!(
                WorkspaceAddress::parse(input).unwrap().url().as_str(),
                expected
            );
        }
        for input in [
            "http://chat.example",
            "http://localhost.example",
            "http://192.168.1.3",
            "https://user@chat.example",
            "https://@chat.example",
            "https://chat.example/?token=x",
            "https://chat.example/#login",
            "file:///tmp/launcher",
            "tauri://localhost",
            "//chat.example",
            "https:////chat.example",
            "https://chat.example/a\\b",
            "https://chat.exam\nple",
            "https://chat.example:0",
        ] {
            assert!(WorkspaceAddress::parse(input).is_err(), "{input}");
        }
    }

    #[test]
    fn embeds_only_the_selected_workspace_origin_for_main_documents() {
        let workspace = WorkspaceAddress::parse("https://chat.example:8443/work").unwrap();
        for (address, expected) in [
            ("https://chat.example:8443/work/login", Route::Allow),
            (
                "https://chat.example:8443/oauth/complete?code=test",
                Route::Allow,
            ),
            ("https://chat.example/work/login", Route::Deny),
            ("http://chat.example:8443/", Route::Deny),
            ("https://login.example/session", Route::Deny),
            ("https://chat.example.other:8443/work", Route::Deny),
            ("https://user@chat.example:8443/work", Route::Deny),
            ("tauri://localhost/index.html", Route::Deny),
            ("blob:https://chat.example:8443/something", Route::Deny),
        ] {
            let url = Url::parse(address).unwrap();
            assert_eq!(
                workspace.route(&url, Frame::Main, false),
                expected,
                "{address}"
            );
        }
    }

    #[test]
    fn routes_only_interactive_https_links_outside_the_main_document() {
        let workspace = WorkspaceAddress::parse("chat.example").unwrap();
        for (address, frame, gesture, expected) in [
            (
                "https://docs.example/link",
                Frame::Main,
                true,
                Route::InBrowser,
            ),
            (
                "https://login.example/oauth",
                Frame::Main,
                false,
                Route::Deny,
            ),
            (
                "https://login.example/oauth",
                Frame::New,
                false,
                Route::Deny,
            ),
            (
                "https://login.example/oauth",
                Frame::New,
                true,
                Route::InBrowser,
            ),
            (
                "https://user@docs.example/link",
                Frame::Main,
                true,
                Route::Deny,
            ),
            ("http://docs.example/link", Frame::New, true, Route::Deny),
            ("mailto:m@example.com", Frame::Main, true, Route::Deny),
            (
                "https://chat.example/work",
                Frame::New,
                true,
                Route::InWorkspace,
            ),
            ("https://chat.example/work", Frame::New, false, Route::Deny),
            (
                "https://embed.example/widget",
                Frame::Child,
                false,
                Route::Allow,
            ),
            (
                "tauri://localhost/index.html",
                Frame::Child,
                false,
                Route::Deny,
            ),
        ] {
            assert_eq!(
                workspace.route(&Url::parse(address).unwrap(), frame, gesture),
                expected
            );
        }
    }

    #[test]
    fn accepts_explicit_identity_providers_and_returns_to_the_workspace() {
        let workspace = WorkspaceAddress::parse("https://chat.example/work")
            .unwrap()
            .with_providers(vec![
                "https://id.example:8443".into(),
                "https://id.example:8443/".into(),
            ])
            .unwrap();
        assert_eq!(workspace.identity_providers(), ["https://id.example:8443"]);
        for (address, expected) in [
            ("https://id.example:8443/oauth/authorize", Route::Allow),
            ("https://id.example:8443/mfa", Route::Allow),
            ("https://chat.example/work/oauth/complete", Route::Allow),
            ("https://id.example/oauth", Route::Deny),
            ("https://id.example.evil:8443/oauth", Route::Deny),
            ("http://id.example:8443/oauth", Route::Deny),
        ] {
            assert_eq!(
                workspace.route(&Url::parse(address).unwrap(), Frame::Main, false),
                expected
            );
        }
        for address in [
            "http://localhost",
            "https://id.example/authorize",
            "https://user@id.example",
            "https://id.example?state=1",
        ] {
            assert!(
                workspace
                    .clone()
                    .with_providers(vec![address.into()])
                    .is_err(),
                "{address}"
            );
        }
    }

    #[test]
    fn launcher_uses_only_its_bundled_document() {
        let unix = Url::parse("tauri://localhost/index.html").unwrap();
        let windows = Url::parse("http://tauri.localhost/index.html").unwrap();
        assert!(launcher_document_for_platform(&unix, false));
        assert!(launcher_document_for_platform(
            &Url::parse("tauri://localhost").unwrap(),
            false
        ));
        assert!(launcher_document_for_platform(&windows, true));
        assert!(!launcher_document_for_platform(&unix, true));
        assert!(!launcher_document_for_platform(&windows, false));
        for address in [
            "https://localhost/index.html",
            "tauri://localhost.evil/index.html",
            "tauri://localhost/other.html",
            "tauri://localhost/index.html?url=x",
            "http://127.0.0.1:5173/index.html",
        ] {
            assert!(
                !launcher_document(&Url::parse(address).unwrap()),
                "{address}"
            );
        }
    }
}
