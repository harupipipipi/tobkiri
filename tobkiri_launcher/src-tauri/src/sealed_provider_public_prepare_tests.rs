//! The public proposal marker describes only a verified packaged Host planner.

use super::*;
use crate::{
    host_contract::ExecutionProfileIdentity, native_harness_bootstrap::VerifiedRegistryLaunch,
    native_provider_prepare_service::PUBLIC_PREPARE_ENV,
};

#[test]
fn provider_public_prepare_marker_requires_its_own_packaged_defaultspack_proof() {
    let identity = ExecutionProfileIdentity::new(
        "defaults",
        format!("sha256:{}", "1".repeat(64)),
        "activation:public-prepare",
        format!("sha256:{}", "2".repeat(64)),
    )
    .unwrap();
    let legacy = VerifiedRegistryLaunch::test_proof(identity.clone(), "catalog");
    let remote = VerifiedRegistryLaunch::test_provider_public_prepare_proof(identity, "catalog");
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
                    environment.provider_public_prepare_marker(role, development),
                    (admitted && role == PythonRole::Defaultspack && !development).then_some("1"),
                );
            }
            assert_eq!(
                packaged_environment_key_allowed(role, OsStr::new(PUBLIC_PREPARE_ENV)),
                role == PythonRole::Defaultspack,
            );
        }
    }
}

#[test]
fn provider_public_prepare_marker_is_not_inherited_or_allowed_in_other_roles() {
    let mut command = Command::new("python");
    command.env(PUBLIC_PREPARE_ENV, "1");
    RoleCommand::packaged(&mut command, PythonRole::Defaultspack)
        .finish()
        .unwrap();
    assert!(!command.get_envs().any(|(key, _)| key == PUBLIC_PREPARE_ENV));
    for role in [PythonRole::Kernel, PythonRole::HostHelper] {
        let mut command = Command::new("python");
        let mut packaged = RoleCommand::packaged(&mut command, role);
        packaged.env(PUBLIC_PREPARE_ENV, "1");
        assert!(packaged.finish().is_err());
    }
}
