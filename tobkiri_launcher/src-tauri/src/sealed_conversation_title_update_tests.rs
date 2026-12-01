//! Only the direct signed Title mutation proof advertises Title publication.

use super::*;
use crate::{
    host_contract::ExecutionProfileIdentity, native_harness_bootstrap::VerifiedRegistryLaunch,
    native_provider_prepare_service::CONVERSATION_TITLE_UPDATE_ENV,
};

#[test]
fn conversation_title_update_marker_requires_its_own_packaged_defaultspack_proof() {
    let identity = ExecutionProfileIdentity::new(
        "defaults",
        format!("sha256:{}", "1".repeat(64)),
        "activation:public-prepare",
        format!("sha256:{}", "2".repeat(64)),
    )
    .unwrap();
    let legacy = VerifiedRegistryLaunch::test_proof(identity.clone(), "catalog");
    let title = VerifiedRegistryLaunch::test_conversation_title_update_proof(identity, "catalog");
    for (proof, admitted) in [(None, false), (Some(&legacy), false), (Some(&title), true)] {
        let (_, environment) = RoleArguments::defaultspack([OsString::from("serve")])
            .unwrap()
            .with_native_registry_admission(proof)
            .split_native_registry_environment();
        for role in [
            PythonRole::Defaultspack,
            PythonRole::Kernel,
            PythonRole::HostHelper,
        ] {
            for development in [false, true] {
                assert_eq!(
                    environment.conversation_title_update_marker(role, development),
                    (admitted && role == PythonRole::Defaultspack && !development).then_some("1"),
                );
            }
            assert_eq!(
                packaged_environment_key_allowed(role, OsStr::new(CONVERSATION_TITLE_UPDATE_ENV)),
                role == PythonRole::Defaultspack,
            );
        }
    }
}

#[test]
fn conversation_title_update_marker_is_not_inherited_or_allowed_in_other_roles() {
    let mut command = Command::new("python");
    command.env(CONVERSATION_TITLE_UPDATE_ENV, "1");
    RoleCommand::packaged(&mut command, PythonRole::Defaultspack)
        .finish()
        .unwrap();
    assert!(!command
        .get_envs()
        .any(|(key, _)| key == CONVERSATION_TITLE_UPDATE_ENV));
    for role in [PythonRole::Kernel, PythonRole::HostHelper] {
        let mut command = Command::new("python");
        let mut packaged = RoleCommand::packaged(&mut command, role);
        packaged.env(CONVERSATION_TITLE_UPDATE_ENV, "1");
        assert!(packaged.finish().is_err());
    }
}

#[test]
fn invalid_native_profile_never_advertises_title_publication() {
    let identity = ExecutionProfileIdentity::new(
        "defaults",
        format!("sha256:{}", "1".repeat(64)),
        "activation:title",
        format!("sha256:{}", "2".repeat(64)),
    )
    .unwrap();
    let mut proof =
        VerifiedRegistryLaunch::test_conversation_title_update_proof(identity, "catalog");
    proof.identity.profile_id = "saved.profile".into();
    let (_, environment) = RoleArguments::defaultspack([OsString::from("serve")])
        .unwrap()
        .with_native_registry_admission(Some(&proof))
        .split_native_registry_environment();
    assert_eq!(
        environment.conversation_title_update_marker(PythonRole::Defaultspack, false),
        None
    );
}
