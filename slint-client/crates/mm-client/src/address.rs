use url::{Host, Url};

use crate::{Error, Result};

pub(crate) fn normalize(input: &str) -> Result<Url> {
    let input = input.trim();
    if input.is_empty()
        || input.len() > 4096
        || input.starts_with('/')
        || input.contains('\\')
        || input
            .chars()
            .any(|ch| ch.is_whitespace() || ch.is_control())
    {
        return Err(Error::Address);
    }
    let target = if input.contains("://") {
        input.to_owned()
    } else {
        format!("https://{input}")
    };
    let (_, rest) = target.split_once("://").ok_or(Error::Address)?;
    let authority = rest.split(['/', '?', '#']).next().ok_or(Error::Address)?;
    let mut url = Url::parse(&target).map_err(|_| Error::Address)?;
    if authority.is_empty()
        || authority.contains('@')
        || url.host().is_none()
        || url.port() == Some(0)
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return Err(Error::Address);
    }
    #[cfg(feature = "native-pilot")]
    if url.scheme() != "http" || url.host() != Some(Host::Ipv4(std::net::Ipv4Addr::LOCALHOST)) {
        return Err(Error::InvalidInput(
            "The native pilot requires a synthetic HTTP server on 127.0.0.1.",
        ));
    }
    match url.scheme() {
        "https" => {}
        "http" if is_loopback(&url) => {}
        "http" => return Err(Error::HttpsRequired),
        _ => return Err(Error::Address),
    }
    let path = url.path().trim_end_matches('/');
    let path = path.strip_suffix("/api/v4").unwrap_or(path).to_owned();
    url.set_path(&path);
    Ok(url)
}

pub(crate) fn endpoint(server: &Url, parts: &[&str]) -> Result<Url> {
    if parts.iter().any(|part| {
        part.is_empty()
            || *part == "."
            || *part == ".."
            || !part
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"_-.+".contains(&byte))
    }) {
        return Err(Error::InvalidInput("Invalid Mattermost identifier."));
    }
    let mut url = server.clone();
    url.path_segments_mut()
        .map_err(|_| Error::Address)?
        .pop_if_empty()
        .extend(["api", "v4"])
        .extend(parts.iter().copied());
    Ok(url)
}

pub(crate) fn is_loopback(url: &Url) -> bool {
    match url.host() {
        Some(Host::Domain(name)) => name == "localhost",
        Some(Host::Ipv4(ip)) => ip.is_loopback(),
        Some(Host::Ipv6(ip)) => ip.is_loopback(),
        None => false,
    }
}

#[cfg(all(test, not(feature = "native-pilot")))]
mod tests {
    use super::*;

    #[test]
    fn normalization_preserves_proxy_path_and_origin() {
        let server = normalize(" HTTPS://Chat.Example:443/team/a%20b/api/v4/ ").unwrap();
        assert_eq!(server.as_str(), "https://chat.example/team/a%20b");
        assert_eq!(
            endpoint(&server, &["users", "me"]).unwrap().as_str(),
            "https://chat.example/team/a%20b/api/v4/users/me"
        );
        assert_eq!(
            normalize("http://[::1]:8000/").unwrap().host_str(),
            Some("[::1]")
        );
        assert!(normalize("http://127.0.0.10:8065").is_ok());
    }

    #[test]
    fn browser_fallback_opens_only_a_canonical_workspace() {
        assert_eq!(
            crate::Client::browser_workspace(" HTTPS://Chat.Example/workspace/api/v4/ ")
                .unwrap()
                .as_str(),
            "https://chat.example/workspace"
        );
        assert_eq!(
            crate::Client::browser_workspace("http://chat.example"),
            Err(Error::HttpsRequired)
        );
        for invalid in [
            "https://secret@chat.example/",
            "https://chat.example/?code=token",
            "https://chat.example/#sso",
            "mattermost://chat.example",
        ] {
            assert!(crate::Client::browser_workspace(invalid).is_err());
        }
    }

    #[test]
    fn untrusted_addresses_and_path_components_are_rejected() {
        for value in [
            "http://chat.example",
            "http://localhost.example",
            "https://user@chat.example",
            "https://@chat.example",
            "https:////chat.example",
            "https://chat.example/#fragment",
            "https://chat.example/?secret=x",
            "file:///tmp/mm",
            "chat.example:0",
            "chat.example\\other",
        ] {
            assert!(normalize(value).is_err(), "{value}");
        }
        let server = normalize("chat.example/mm").unwrap();
        for part in ["..", "%2e%2e", "a/b", "https://other.example", "a?b"] {
            assert!(endpoint(&server, &["channels", part]).is_err(), "{part}");
        }
    }
}

#[cfg(all(test, feature = "native-pilot"))]
#[test]
fn native_pilot_rejects_nonfixture_origins() {
    assert!(normalize("http://127.0.0.1:8080").is_ok());
    for origin in [
        "https://example.invalid",
        "http://localhost:8080",
        "http://[::1]:8080",
    ] {
        assert!(normalize(origin).is_err());
    }
}
