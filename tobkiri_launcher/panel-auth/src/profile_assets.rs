//! Portable classification for the selected Profile's public UI assets.
//!
//! This module does not choose a Profile, authorize a request, read files, or
//! resolve an asset inventory. The caller resolves each candidate against
//! the authenticated Host capture's selected inventory.

/// The result of classifying a request path against the Profile UI mounts.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ProfileUiRoute {
    /// The path is outside these UI mounts.
    Outside,
    /// The path names a UI mount but has malformed asset path syntax.
    Invalid,
    /// A safe candidate to check against the selected capture's declarations.
    Candidate(ProfileUiAssetCandidate),
}

/// A canonical relative candidate and its mount's optional SPA fallback.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProfileUiAssetCandidate {
    relative: String,
    fallback: Option<&'static str>,
}

impl ProfileUiAssetCandidate {
    /// Return the canonical candidate path relative to the selected Pack root.
    pub fn relative(&self) -> &str {
        &self.relative
    }

    /// Return the canonical SPA index path when this route allows fallback.
    pub fn fallback(&self) -> Option<&'static str> {
        self.fallback
    }
}

/// A canonical static asset candidate for the one-shot native approval page.
///
/// Its constructor is private so callers cannot supply a shell fallback or an
/// arbitrary Pack path to the approval listener.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ApprovalUiAssetCandidate {
    relative: String,
}

impl ApprovalUiAssetCandidate {
    /// Return the canonical path relative to the selected Pack root.
    pub fn relative(&self) -> &str {
        &self.relative
    }
}

pub(crate) fn approval_ui_shell_candidate() -> ApprovalUiAssetCandidate {
    ApprovalUiAssetCandidate {
        relative: "ui/shell.html".to_owned(),
    }
}

pub(crate) fn classify_approval_static_path(
    request_path: &str,
) -> Option<ApprovalUiAssetCandidate> {
    let raw_path = request_path.strip_prefix("/static/")?;
    if raw_path.is_empty()
        || raw_path.ends_with('/')
        || !raw_path
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"/-._".contains(&byte))
    {
        return None;
    }

    let decoded = strict_percent_decode(raw_path)?;
    if decoded != raw_path || !is_safe_asset_path(&decoded) {
        return None;
    }

    Some(ApprovalUiAssetCandidate {
        relative: format!("ui/{decoded}"),
    })
}

/// Classify a path on the authenticated Profile's static UI mounts.
///
/// The entire remainder under `/p` is an asset candidate, never a Profile
/// selector. Code-bearing navigation uses a separate active Profile check.
pub fn classify_profile_ui_path(request_path: &str) -> ProfileUiRoute {
    for (prefix, spa_fallback) in [
        ("/p", true),
        ("/chat", true),
        ("/static", false),
        ("/desktops", true),
        ("/approval", true),
    ] {
        if let Some(remainder) = mount_remainder(request_path, prefix) {
            return classify_mount_remainder(remainder, spa_fallback);
        }
    }

    ProfileUiRoute::Outside
}

/// Select a static MIME type from the resolved candidate's actual suffix.
///
/// The caller should pass the relative path that was actually found in the
/// selected declaration inventory, including the SPA index when used.
pub fn mime_type_for_relative_path(resolved_relative: &str) -> &'static str {
    let name = resolved_relative
        .rsplit('/')
        .next()
        .unwrap_or(resolved_relative);
    let Some((_, suffix)) = name.rsplit_once('.') else {
        return "application/octet-stream";
    };

    match suffix.to_ascii_lowercase().as_str() {
        "html" => "text/html; charset=utf-8",
        "js" => "application/javascript; charset=utf-8",
        "css" => "text/css; charset=utf-8",
        "json" => "application/json; charset=utf-8",
        "map" => "application/json",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "svg" => "image/svg+xml",
        "ico" => "image/x-icon",
        "woff" => "font/woff",
        "woff2" => "font/woff2",
        "ttf" => "font/ttf",
        "wasm" => "application/wasm",
        "webp" => "image/webp",
        "txt" | "md" => "text/plain; charset=utf-8",
        _ => "application/octet-stream",
    }
}

fn mount_remainder<'a>(request_path: &'a str, prefix: &str) -> Option<&'a str> {
    if request_path == prefix {
        Some("")
    } else {
        request_path
            .strip_prefix(prefix)
            .filter(|remainder| remainder.starts_with('/'))
    }
}

fn classify_mount_remainder(remainder: &str, spa_fallback: bool) -> ProfileUiRoute {
    if remainder.is_empty() || remainder == "/" {
        return shell_candidate();
    }

    let Some(raw_asset_path) = remainder.strip_prefix('/') else {
        return ProfileUiRoute::Invalid;
    };
    if raw_asset_path.is_empty() {
        return shell_candidate();
    }

    let Some(decoded) = strict_percent_decode(raw_asset_path) else {
        return ProfileUiRoute::Invalid;
    };
    let trailing_slash = decoded.ends_with('/');
    let canonical_path = decoded.strip_suffix('/').unwrap_or(&decoded);
    if !is_safe_asset_path(canonical_path) || (trailing_slash && basename_has_dot(canonical_path)) {
        return ProfileUiRoute::Invalid;
    }

    let fallback = (spa_fallback && !basename_has_dot(canonical_path)).then_some("ui/shell.html");
    ProfileUiRoute::Candidate(ProfileUiAssetCandidate {
        relative: format!("ui/{canonical_path}"),
        fallback,
    })
}

fn shell_candidate() -> ProfileUiRoute {
    ProfileUiRoute::Candidate(ProfileUiAssetCandidate {
        relative: "ui/shell.html".to_owned(),
        fallback: None,
    })
}

fn strict_percent_decode(value: &str) -> Option<String> {
    let source = value.as_bytes();
    let mut decoded = Vec::with_capacity(source.len());
    let mut index = 0;
    while index < source.len() {
        if source[index] != b'%' {
            decoded.push(source[index]);
            index += 1;
            continue;
        }
        let high = *source.get(index + 1)?;
        let low = *source.get(index + 2)?;
        decoded.push((hex_value(high)? << 4) | hex_value(low)?);
        index += 3;
    }
    String::from_utf8(decoded).ok()
}

fn hex_value(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

fn is_safe_asset_path(decoded: &str) -> bool {
    if decoded.is_empty()
        || decoded.starts_with('/')
        || decoded.ends_with('/')
        || decoded.contains(['\\', '\0', '%'])
        || decoded.chars().any(char::is_control)
    {
        return false;
    }

    decoded.split('/').all(|component| {
        !component.is_empty()
            && component != "."
            && component != ".."
            && !component.starts_with('.')
    })
}

fn basename_has_dot(path: &str) -> bool {
    path.rsplit('/')
        .next()
        .is_some_and(|basename| basename.contains('.'))
}

#[cfg(test)]
mod tests {
    use super::{ProfileUiRoute, classify_profile_ui_path, mime_type_for_relative_path};

    fn candidate(path: &str) -> super::ProfileUiAssetCandidate {
        match classify_profile_ui_path(path) {
            ProfileUiRoute::Candidate(candidate) => candidate,
            other => panic!("expected candidate, got {other:?}"),
        }
    }

    #[test]
    fn active_profile_root_uses_the_declared_spa_fallback() {
        for path in ["/p/default", "/p/default/"] {
            let candidate = candidate(path);
            assert_eq!(candidate.relative(), "ui/default");
            assert_eq!(candidate.fallback(), Some("ui/shell.html"));
        }
    }

    #[test]
    fn authenticated_profile_mount_retains_legacy_spa_routes() {
        assert_eq!(candidate("/p").relative(), "ui/shell.html");
        let thread = candidate("/p/thread/one");
        assert_eq!(thread.relative(), "ui/thread/one");
        assert_eq!(thread.fallback(), Some("ui/shell.html"));
    }

    #[test]
    fn profile_segment_stays_in_the_candidate_path() {
        let spa_route = candidate("/p/defaults/chat");
        assert_eq!(spa_route.relative(), "ui/defaults/chat");
        assert_eq!(spa_route.fallback(), Some("ui/shell.html"));

        let profile_page = candidate("/p/defaults/shell.html");
        assert_eq!(profile_page.relative(), "ui/defaults/shell.html");
        assert_eq!(profile_page.fallback(), None);

        let static_shell = candidate("/static/shell.html");
        assert_eq!(static_shell.relative(), "ui/shell.html");
        assert_ne!(profile_page.relative(), static_shell.relative());
    }

    #[test]
    fn mount_boundaries_and_spa_policies_match_the_python_declarations() {
        assert_eq!(classify_profile_ui_path("/panel"), ProfileUiRoute::Outside);
        assert_eq!(classify_profile_ui_path("/chatty"), ProfileUiRoute::Outside);

        let chat = candidate("/chat/history");
        assert_eq!(chat.relative(), "ui/history");
        assert_eq!(chat.fallback(), Some("ui/shell.html"));

        let trailing_slash = candidate("/chat/history/");
        assert_eq!(trailing_slash.relative(), "ui/history");
        assert_eq!(trailing_slash.fallback(), Some("ui/shell.html"));

        let static_asset = candidate("/static/icons");
        assert_eq!(static_asset.relative(), "ui/icons");
        assert_eq!(static_asset.fallback(), None);

        let approval = candidate("/approval/request/123");
        assert_eq!(approval.relative(), "ui/request/123");
        assert_eq!(approval.fallback(), Some("ui/shell.html"));

        let desktop = candidate("/desktops/active");
        assert_eq!(desktop.fallback(), Some("ui/shell.html"));
    }

    #[test]
    fn declared_asset_pages_stay_candidates_without_fallback() {
        let page = candidate("/p/default/approval.html");
        assert_eq!(page.relative(), "ui/default/approval.html");
        assert_eq!(page.fallback(), None);
    }

    #[test]
    fn path_is_decoded_once_and_unsafe_components_are_denied() {
        let encoded_space = candidate("/chat/work%20space");
        assert_eq!(encoded_space.relative(), "ui/work space");
        assert_eq!(encoded_space.fallback(), Some("ui/shell.html"));

        for path in [
            "/chat/%2e%2e/secret.js",
            "/chat/%252e%252e/secret.js",
            "/chat/.hidden/page",
            "/chat/a//b",
            "/chat/app.js/",
            "/chat/a//",
            "/chat/%",
            "/chat/%FF",
            "/chat/..%5csecret",
        ] {
            assert_eq!(
                classify_profile_ui_path(path),
                ProfileUiRoute::Invalid,
                "unsafe request path should be denied: {path}"
            );
        }
    }

    #[test]
    fn encoded_utf8_stays_inside_the_declared_ui_namespace() {
        let route = candidate("/p/caf%C3%A9/settings");
        assert_eq!(route.relative(), "ui/café/settings");
        assert_eq!(route.fallback(), Some("ui/shell.html"));
    }

    #[test]
    fn mime_type_uses_the_actual_resolved_suffix() {
        assert_eq!(
            mime_type_for_relative_path("ui/shell.html"),
            "text/html; charset=utf-8"
        );
        assert_eq!(
            mime_type_for_relative_path("ui/assets/app.JS"),
            "application/javascript; charset=utf-8"
        );
        assert_eq!(
            mime_type_for_relative_path("ui/assets/manifest.JSON"),
            "application/json; charset=utf-8"
        );
        assert_eq!(
            mime_type_for_relative_path("ui/assets/app.MAP"),
            "application/json"
        );
        assert_eq!(
            mime_type_for_relative_path("ui/assets/font.woff2"),
            "font/woff2"
        );
        assert_eq!(
            mime_type_for_relative_path("ui/unknown.bin"),
            "application/octet-stream"
        );
    }
}
