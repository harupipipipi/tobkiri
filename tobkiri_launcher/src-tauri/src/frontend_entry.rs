//! Web entry selection from a verified Application map. No execution grants.

use std::collections::{BTreeMap, BTreeSet};

use anyhow::{bail, Context, Result};
use serde::Deserialize;
use serde_json::Value;

#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub(crate) struct FrontendEntry {
    pub entry_id: String,
    pub route: String,
    #[serde(rename = "match")]
    pub route_match: String,
    pub contribution_id: String,
    pub implementation: String,
    pub label: String,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct FrontendEntries {
    default_entry_id: String,
    entries: Vec<FrontendEntry>,
}

/// A selected declaration and the exact map artifact that contains it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct VerifiedFrontendEntry {
    pub entry: FrontendEntry,
    pub map_digest: String,
    /// Every route in the same verified Application map. These declarations
    /// select presentation surfaces; they are not execution grants.
    pub application_routes: Vec<VerifiedFrontendRoute>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct VerifiedFrontendRoute {
    pub route: String,
    pub route_match: String,
}

/// The unambiguous read routes retained from a verified map artifact.
/// These declarations select targets without granting execution.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct VerifiedFrontendReads {
    namespace: String,
    routes: BTreeMap<String, FrontendReadRoute>,
}

#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub(crate) struct FrontendContractTarget {
    pub contribution_id: String,
    pub contract_id: String,
    pub operation_id: String,
    pub provider_id: String,
    pub function_id: String,
    pub allowed_payload_keys: Vec<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct FrontendContractRoute {
    #[serde(rename = "method")]
    _method: String,
    path: String,
    presentation: String,
    targets: Vec<FrontendContractTarget>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct FrontendReadRoute {
    pub presentation: String,
    pub target: FrontendContractTarget,
}

impl VerifiedFrontendReads {
    /// Index singleton GET targets from a map with an implicit activation.
    /// The caller verifies the artifact and the current Profile selection.
    pub(crate) fn resolve(map: &Value, namespace: &str) -> Option<Self> {
        if [
            "profile_id",
            "profile_revision",
            "activation_id",
            "plan_digest",
        ]
        .iter()
        .any(|key| map.get(key).is_some())
        {
            // An explicit map context needs its own comparison with the active
            // Profile. Until supported, the native owner cannot use this map.
            return None;
        }
        let reads = map.get("routes")?.as_array()?.iter().filter(|row| {
            row.get("method")
                .and_then(Value::as_str)
                .is_some_and(|method| method.eq_ignore_ascii_case("GET"))
        });
        let mut seen = BTreeSet::new();
        let mut routes = BTreeMap::new();
        for value in reads {
            let route = FrontendContractRoute::deserialize(value).ok()?;
            if !route.path.starts_with("/api/")
                || route.presentation.is_empty()
                || route.targets.is_empty()
                || !seen.insert(route.path.clone())
                || route.targets.iter().any(|target| !target.is_valid())
            {
                return None;
            }
            if let [target] = route.targets.as_slice() {
                routes.insert(
                    route.path,
                    FrontendReadRoute {
                        presentation: route.presentation,
                        target: target.clone(),
                    },
                );
            }
        }
        Some(Self {
            namespace: namespace.to_owned(),
            routes,
        })
    }

    #[cfg(any(test, all(target_os = "macos", feature = "native-first-setup")))]
    pub(crate) fn get(
        &self,
        method: &str,
        namespace: &str,
        path: &str,
    ) -> Option<&FrontendReadRoute> {
        if method == "GET" && namespace == self.namespace {
            return self.routes.get(path);
        }
        None
    }
}

impl FrontendContractTarget {
    fn is_valid(&self) -> bool {
        let fields = [
            &self.contribution_id,
            &self.contract_id,
            &self.operation_id,
            &self.provider_id,
            &self.function_id,
        ];
        let keys: BTreeSet<_> = self.allowed_payload_keys.iter().collect();
        fields.iter().all(|value| !value.is_empty())
            && keys.iter().all(|key| !key.is_empty())
            && keys.len() == self.allowed_payload_keys.len()
    }
}

impl VerifiedFrontendRoute {
    pub(crate) fn matches(&self, route: &str) -> bool {
        route == self.route
            || (self.route_match == "subpath"
                && route
                    .strip_prefix(self.route.trim_end_matches('/'))
                    .is_some_and(|suffix| suffix.starts_with('/')))
    }
}

/// Resolve an explicit Profile entry, or the map's explicit default.
/// The caller verifies the map bytes, manifest and Profile before calling.
pub(crate) fn resolve(
    map: &Value,
    map_digest: &str,
    requested_entry: Option<&Value>,
) -> Result<VerifiedFrontendEntry> {
    let raw = map
        .get("frontend")
        .context("Application has no frontend entries")?;
    if serde_json::to_vec(raw)?.len() > 64 * 1024 {
        bail!("Application frontend declaration exceeds its limit");
    }
    let declaration: FrontendEntries = serde_json::from_value(raw.clone())
        .context("Application frontend declaration is malformed")?;
    if declaration.entries.is_empty() || declaration.entries.len() > 64 {
        bail!("Application frontend entries are invalid");
    }
    let mut identities = BTreeSet::new();
    let mut contributions = BTreeSet::new();
    let mut routes = BTreeSet::new();
    for entry in &declaration.entries {
        if !valid_id(&entry.entry_id)
            || !valid_id(&entry.contribution_id)
            || !valid_id(&entry.implementation)
            || entry.label.trim().is_empty()
            || entry.label.chars().count() > 256
            || !matches!(entry.route_match.as_str(), "exact" | "subpath")
            || (entry.route_match == "subpath" && entry.route == "/")
            || !valid_route(&entry.route)
        {
            bail!("Application frontend entry is invalid");
        }
        if !identities.insert(&entry.entry_id)
            || !contributions.insert(&entry.contribution_id)
            || !routes.insert(&entry.route)
        {
            bail!("Application frontend entry is ambiguous");
        }
    }
    for entry in &declaration.entries {
        let prefix = format!("{}/", entry.route.trim_end_matches('/'));
        if entry.route_match == "subpath"
            && routes
                .iter()
                .any(|route| **route != entry.route && route.starts_with(&prefix))
        {
            bail!("Application frontend routes overlap");
        }
    }
    if !identities.contains(&declaration.default_entry_id) {
        bail!("Application frontend default entry is missing");
    }
    let selected = match requested_entry {
        Some(value) => value
            .as_str()
            .context("Profile frontend entry ID is invalid")?,
        None => &declaration.default_entry_id,
    };
    let entry = declaration
        .entries
        .iter()
        .find(|entry| entry.entry_id == selected)
        .context("Profile frontend entry is not declared by the Application")?;
    let application_routes = declaration
        .entries
        .iter()
        .map(|candidate| VerifiedFrontendRoute {
            route: candidate.route.clone(),
            route_match: candidate.route_match.clone(),
        })
        .collect();
    Ok(VerifiedFrontendEntry {
        entry: entry.clone(),
        map_digest: map_digest.to_owned(),
        application_routes,
    })
}

fn valid_id(value: &str) -> bool {
    value.len() <= 128
        && !["rumi.", "rumiai.", "viewer.", "legacy."]
            .iter()
            .any(|prefix| value.starts_with(prefix))
        && value.as_bytes().first().is_some_and(u8::is_ascii_lowercase)
        && value.split(['.', '_', '-']).all(|segment| {
            !segment.is_empty()
                && segment
                    .bytes()
                    .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit())
        })
}

fn valid_route(route: &str) -> bool {
    route.len() <= 1024
        && (route == "/"
            || (route.starts_with('/')
                && route[1..].split('/').all(|segment| {
                    !segment.is_empty()
                        && segment
                            .bytes()
                            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
                })))
}

#[cfg(test)]
pub(crate) fn test_binding() -> VerifiedFrontendEntry {
    resolve(&serde_json::json!({"frontend": {"default_entry_id": "main", "entries": [{
        "entry_id": "main", "route": "/workbench", "match": "exact",
        "contribution_id": "fixture.main", "implementation": "fixture.workbench", "label": "Workbench"
    }]}}), &format!("sha256:{}", "a".repeat(64)), None).unwrap()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn map() -> Value {
        json!({"frontend": {"default_entry_id": "work", "entries": [
            {"entry_id": "chat", "route": "/conversation", "match": "exact",
             "contribution_id": "example.chat", "implementation": "example.chat", "label": "Chat"},
            {"entry_id": "work", "route": "/workbench", "match": "exact",
             "contribution_id": "example.work", "implementation": "example.work", "label": "Workbench"}
        ]}})
    }

    #[test]
    fn non_chat_default_and_explicit_profile_entry_are_resolved_without_first_fallback() {
        let resolved = resolve(&map(), "digest", None).unwrap();
        assert_eq!(resolved.entry.route, "/workbench");
        assert_eq!(
            resolved.application_routes,
            vec![
                VerifiedFrontendRoute {
                    route: "/conversation".into(),
                    route_match: "exact".into(),
                },
                VerifiedFrontendRoute {
                    route: "/workbench".into(),
                    route_match: "exact".into(),
                },
            ]
        );
        assert_eq!(
            resolve(&map(), "digest", Some(&json!("chat")))
                .unwrap()
                .entry
                .route,
            "/conversation"
        );
        for selected in [json!("unknown"), json!(null), json!(["chat"])] {
            assert!(resolve(&map(), "digest", Some(&selected)).is_err());
        }
        let mut missing = map();
        missing["frontend"]["default_entry_id"] = json!("absent");
        assert!(resolve(&missing, "digest", None).is_err());
        assert!(resolve(&json!({}), "digest", None).is_err());
    }

    #[test]
    fn external_query_fragment_traversal_and_ambiguous_entries_are_rejected() {
        let mut catchall = map();
        catchall["frontend"]["entries"]
            .as_array_mut()
            .unwrap()
            .truncate(1);
        catchall["frontend"]["default_entry_id"] = json!("chat");
        catchall["frontend"]["entries"][0]["route"] = json!("/");
        catchall["frontend"]["entries"][0]["match"] = json!("subpath");
        assert!(resolve(&catchall, "digest", None).is_err());
        for route in [
            "https://example.test",
            "//host",
            "/chat?token=x",
            "/chat#code",
            "/../chat",
            "/%2fchat",
            "/a//b",
            "/a/",
        ] {
            let mut invalid = map();
            invalid["frontend"]["entries"][1]["route"] = json!(route);
            assert!(resolve(&invalid, "digest", None).is_err(), "{route}");
        }
        for field in ["entry_id", "route", "contribution_id"] {
            let mut invalid = map();
            invalid["frontend"]["entries"][1][field] =
                invalid["frontend"]["entries"][0][field].clone();
            assert!(resolve(&invalid, "digest", None).is_err(), "{field}");
        }
    }

    #[test]
    fn launch_binding_detects_map_route_and_implementation_changes() {
        let first = resolve(&map(), "map-a", None).unwrap();
        assert_ne!(first, resolve(&map(), "map-b", None).unwrap());
        for (field, value) in [
            ("route", "/different"),
            ("implementation", "example.other"),
            ("contribution_id", "example.other"),
        ] {
            let mut changed = map();
            changed["frontend"]["entries"][1][field] = json!(value);
            assert_ne!(first, resolve(&changed, "map-a", None).unwrap());
        }
    }

    #[test]
    fn verified_route_matching_is_exact_or_segment_bounded() {
        let exact = VerifiedFrontendRoute {
            route: "/chat".into(),
            route_match: "exact".into(),
        };
        let subpath = VerifiedFrontendRoute {
            route: "/share".into(),
            route_match: "subpath".into(),
        };
        for route in ["/chat", "/share", "/share/one", "/share/one/two"] {
            assert!(
                if route == "/chat" {
                    exact.matches(route)
                } else {
                    subpath.matches(route)
                },
                "{route}"
            );
        }
        for route in ["/chat/one", "/chatty", "/shared", "/shareevil"] {
            assert!(!exact.matches(route) && !subpath.matches(route), "{route}");
        }
    }
}
