//! Only the original interactive execute proof advertises remote publication.

use super::*;
use crate::{
    host_contract::ExecutionProfileIdentity, native_harness_bootstrap::VerifiedRegistryLaunch,
    native_provider_prepare_service::REMOTE_PROVIDER_PUBLICATION_ENV,
};

#[test]
fn remote_provider_publication_marker_requires_its_own_packaged_defaultspack_proof() {
    let identity = ExecutionProfileIdentity::new(
        "defaults",
        format!("sha256:{}", "1".repeat(64)),
        "activation:public-prepare",
        format!("sha256:{}", "2".repeat(64)),
    )
    .unwrap();
    let legacy = VerifiedRegistryLaunch::test_proof(identity.clone(), "catalog");
    let remote =
        VerifiedRegistryLaunch::test_remote_provider_publication_proof(identity, "catalog");
    for (proof, admitted) in [(None, false), (Some(&legacy), false), (Some(&remote), true)] {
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
                    environment.remote_provider_publication_marker(role, development),
                    (admitted && role == PythonRole::Defaultspack && !development).then_some("1"),
                );
            }
            assert_eq!(
                packaged_environment_key_allowed(role, OsStr::new(REMOTE_PROVIDER_PUBLICATION_ENV)),
                role == PythonRole::Defaultspack,
            );
        }
    }
}

#[test]
fn remote_provider_publication_marker_is_not_inherited_or_allowed_in_other_roles() {
    let mut command = Command::new("python");
    command.env(REMOTE_PROVIDER_PUBLICATION_ENV, "1");
    RoleCommand::packaged(&mut command, PythonRole::Defaultspack)
        .finish()
        .unwrap();
    assert!(!command
        .get_envs()
        .any(|(key, _)| key == REMOTE_PROVIDER_PUBLICATION_ENV));
    for role in [PythonRole::Kernel, PythonRole::HostHelper] {
        let mut command = Command::new("python");
        let mut packaged = RoleCommand::packaged(&mut command, role);
        packaged.env(REMOTE_PROVIDER_PUBLICATION_ENV, "1");
        assert!(packaged.finish().is_err());
    }
}
