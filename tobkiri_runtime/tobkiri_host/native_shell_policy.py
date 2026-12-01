"""Request-scoped native binding for the locked Shell policy operation."""

from core_runtime.native_provider_prepare_ipc import SHELL_POLICY_MINIMUM_MEMORY

from .native_wasm_invocation import NativeWasmInvocationBackend


SHELL_POLICY_CONTRACT = "tobkiri.service.shell.inspect.v1"
SHELL_POLICY_OPERATION = (
    SHELL_POLICY_CONTRACT,
    "rumi_shell_policy_pack.shell-inspect",
)
SHELL_POLICY_FUNCTION = "rumi_shell_policy_pack.shell-policy.inspect"
SHELL_POLICY_ARTIFACT = (
    "sha256:cc6420af77762ffc3d982f4c1275027af04c01548495c0d366ec112e33195b8b"
)
SHELL_POLICY_IMPLEMENTATION = (
    "sha256:4474513154ced3474da4db2d6bf90ece67c0da9406ee3ac392660d7bd9ddcf51"
)
SHELL_POLICY_CONTRACT_REVISION = (
    "sha256:186479de12112205be50ff0f0cc3a9e6ffb80e5b225bf84ebd30d539a12efe7b"
)

SHELL_EXECUTE_CALLER_ARTIFACT = (
    "sha256:afc4be167b207b364b6f7b5907264bb735def147c56aab45613657d8d4e97116"
)
SHELL_EXECUTE_CALLER_IMPLEMENTATION = (
    "sha256:be5f4ef07602eff90de1cfde2e04db7fe98acb2827c17b7f3136292940582145"
)
SHELL_EXECUTE_CALLER_CONTRACT_REVISION = (
    "sha256:fff0c0fa594d2dbfa06859e2f6c14748978cbb75dff4ec133d390f5001e1eab9"
)
SHELL_POLICY_CALLERS = (
    (
        "prepare",
        "rumi_shell_execute_pack.shell-prepare.service",
        "rumi_shell_execute_pack.shell-prepare",
    ),
    (
        "execute",
        "rumi_shell_execute_pack.shell-execute.service",
        "rumi_shell_execute_pack.shell-execute",
    ),
)
SHELL_EXECUTE_CONTRACT = "tobkiri.service.shell.execute.v1"


class NativeShellPolicyBackend(NativeWasmInvocationBackend):
    """Run a signed Shell policy edge through the managed Launcher."""

    backend_id = "tobkiri.native-shell-policy-v1"
    memory_reservation_bytes = SHELL_POLICY_MINIMUM_MEMORY
