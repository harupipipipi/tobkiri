"""Host coordinator for one approval-gated existing Provider invocation.

This module intentionally adds no executor, virtual machine, or Provider
implementation.  It selects signed prepare/execute edges, stores the Broker's
existing prepared snapshot through ``PendingEffectController``, and resumes it
through the same Broker after the Host-owned approval has been settled.
"""

from __future__ import annotations

import json
import re
import secrets
import shlex
import sys
import time
from dataclasses import dataclass
from typing import Any, Callable, ContextManager, Mapping, TypedDict

from core_runtime.authority.v4 import AuthorityScope
from core_runtime.workspace_mount_effect import (
    project_mount_presentation, validate_project_plan,
)
from core_runtime.workspace_task_effect import (
    workspace_task_payload,
    workspace_task_snapshot,
)
from tobkiri_host.broker import PreparedInvocation, RequestBroker
from tobkiri_host.interactive_effects import (
    _PreparedExecutionGuardKwargs,
    PendingEffectController,
    PendingEffectStatus,
)
from tobkiri_host.models import InvocationFrame, OpaqueAuthorityRef, RequestContext
from tobkiri_host.ports import (
    InteractiveEffectOwnerQuery,
    InteractiveEffectLookupQuery,
    InteractiveEffectPort,
    InteractiveEffectPrepareCommand,
    InteractiveEffectStatus,
)
from tobkiri_protocol.canonical import canonical_digest
from tobkiri_protocol.workspace_task_v1 import EXECUTE, PREPARE, TASK_CONTRACT


class _EffectResumeKwargs(TypedDict, total=False):
    """Finite live Host arguments forwarded to the existing effect controller."""

    synchronous_dispatch: bool
    dispatch_scope: Callable[[RequestContext], ContextManager[_PreparedExecutionGuardKwargs]]


class InteractiveEffectUnavailable(PermissionError):
    """Fail-closed public error for unavailable interactive future effects."""


INTERACTIVE_EFFECT_COORDINATOR_CONTRACT_ID = "tobkiri.service.interactive-effect.v1"
INTERACTIVE_EFFECT_COORDINATOR_OPERATION_ID = "interactive_effect.manage"


@dataclass(frozen=True)
class InteractiveEffectSpec:
    """One finite UI kind and its signed prepare/execute operations."""

    kind: str
    prepare_contract_id: str
    prepare_operation_id: str
    execute_contract_id: str
    execute_operation_id: str


INTERACTIVE_EFFECT_SPECS: Mapping[str, InteractiveEffectSpec] = {
    "chat_message_send": InteractiveEffectSpec(
        kind="chat_message_send",
        prepare_contract_id="tobkiri.service.chat.message.send.v1",
        prepare_operation_id="rumi_default_tools_pack.chat-message-prepare",
        execute_contract_id="tobkiri.service.chat.message.send.v1",
        execute_operation_id="rumi_default_tools_pack.chat-message-send",
    ),
    "file_create": InteractiveEffectSpec(
        kind="file_create",
        prepare_contract_id="tobkiri.service.file.create.v1",
        prepare_operation_id="rumi_default_tools_pack.file-create-prepare",
        execute_contract_id="tobkiri.service.file.create.v1",
        execute_operation_id="rumi_default_tools_pack.file-create",
    ),
    "workspace_task": InteractiveEffectSpec(
        kind="workspace_task",
        prepare_contract_id=TASK_CONTRACT,
        prepare_operation_id=PREPARE,
        execute_contract_id=TASK_CONTRACT,
        execute_operation_id=EXECUTE,
    ),
    "mcp_connect": InteractiveEffectSpec(
        kind="mcp_connect",
        prepare_contract_id="tobkiri.service.mcp.connection.v1",
        prepare_operation_id="mcp.connection.prepare",
        execute_contract_id="tobkiri.service.mcp.connection.v1",
        execute_operation_id="mcp.connection.connect",
    ),
    "workspace_mount": InteractiveEffectSpec(
        kind="workspace_mount", prepare_contract_id="tobkiri.service.workspace.project.v1",
        prepare_operation_id="workspace.mount.prepare", execute_contract_id="tobkiri.service.workspace.project.v1",
        execute_operation_id="workspace.mount.execute",
    ),
    "provider_model_access": InteractiveEffectSpec(
        kind="provider_model_access",
        prepare_contract_id="tobkiri.action.ai.provider.registry.manage.v1",
        prepare_operation_id="rumi_provider_registry_pack.model-access-prepare",
        execute_contract_id="tobkiri.action.ai.provider.registry.manage.v1",
        execute_operation_id="rumi_provider_registry_pack.model-access-save",
    ),
    "provider_configure": InteractiveEffectSpec(
        kind="provider_configure",
        prepare_contract_id="tobkiri.action.ai.provider.registry.manage.v1",
        prepare_operation_id="rumi_provider_registry_pack.provider-configure-prepare",
        execute_contract_id="tobkiri.action.ai.provider.registry.manage.v1",
        execute_operation_id="rumi_provider_registry_pack.provider-configure",
    ),
    "shell_execute": InteractiveEffectSpec(
        kind="shell_execute",
        prepare_contract_id="tobkiri.service.shell.execute.v1",
        prepare_operation_id="rumi_shell_execute_pack.shell-prepare",
        execute_contract_id="tobkiri.service.shell.execute.v1",
        execute_operation_id="rumi_shell_execute_pack.shell-execute",
    ),
    "git_commit": InteractiveEffectSpec(
        kind="git_commit",
        prepare_contract_id="tobkiri.service.git.write.v1",
        prepare_operation_id="rumi_git_write_pack.git-commit-prepare",
        execute_contract_id="tobkiri.service.git.write.v1",
        execute_operation_id="rumi_git_write_pack.git-commit",
    ),
    "git_restore": InteractiveEffectSpec(
        kind="git_restore",
        prepare_contract_id="tobkiri.service.git.write.v1",
        prepare_operation_id="rumi_git_write_pack.git-restore-prepare",
        execute_contract_id="tobkiri.service.git.write.v1",
        execute_operation_id="rumi_git_write_pack.git-restore",
    ),
    "git_apply_patch": InteractiveEffectSpec(
        kind="git_apply_patch",
        prepare_contract_id="tobkiri.service.git.write.v1",
        prepare_operation_id="rumi_git_write_pack.git-apply-patch-prepare",
        execute_contract_id="tobkiri.service.git.write.v1",
        execute_operation_id="rumi_git_write_pack.git-apply-patch",
    ),
    "git_push": InteractiveEffectSpec(
        kind="git_push",
        prepare_contract_id="tobkiri.service.git.publish.v1",
        prepare_operation_id="rumi_git_publish_pack.git-push-prepare",
        execute_contract_id="tobkiri.service.git.publish.v1",
        execute_operation_id="rumi_git_publish_pack.git-push",
    ),
}


@dataclass(frozen=True)
class CapturedInteractiveEffectRoute:
    """Host-captured signed path for one finite interactive effect kind."""

    spec: InteractiveEffectSpec
    coordinator_principal: OpaqueAuthorityRef
    execute_target_principal: OpaqueAuthorityRef
    execute_ceiling: AuthorityScope


ModelAccessEffectValidator = Callable[[Mapping[str, Any], Mapping[str, Any]], bool]


class HostInteractiveEffectService(InteractiveEffectPort):
    """Owner-bound coordinator over a finite captured Profile edge set."""

    _EXPIRY_SECONDS = 300.0
    _MAX_REQUEST_BYTES = 1024 * 1024
    _FORBIDDEN_AUTHORITY_FIELDS = frozenset(
        {
            "approved",
            "approval",
            "approval_id",
            "approval_token",
            "authority_receipt",
            "authority_token",
            "client_token",
            "domain",
            "domain_id",
            "grant",
            "grant_id",
            "backend",
            "backend_id",
            "principal",
            "principal_id",
            "provider",
            "provider_id",
            "publisher",
            "publisher_lineage",
            "presentation",
            "redacted_metadata",
            "receipt",
            "scope",
            "token",
            "target",
            "target_principal",
        }
    )

    def __init__(
        self,
        *,
        policy_effect_authorization_port: Any | None = None,
        broker: RequestBroker,
        controller: PendingEffectController,
        routes: tuple[CapturedInteractiveEffectRoute, ...],
        context_for_execute: Callable[[CapturedInteractiveEffectRoute, RequestContext], RequestContext],
        assert_current_capture: Callable[[], None],
        profile_id: str,
        activation_id: str,
        plan_digest: str,
        security_epoch: int,
        clock: Callable[[], float] = time.time,
        resume_invocation_scope: Any | None = None,
        model_access_effect_validator: ModelAccessEffectValidator | None = None,
    ) -> None:
        if not routes:
            raise InteractiveEffectUnavailable("interactive effect is unavailable")
        route_map = {route.spec.kind: route for route in routes}
        if len(route_map) != len(routes):
            raise InteractiveEffectUnavailable("interactive effect is unavailable")
        coordinator_ids = {route.coordinator_principal.value for route in routes}
        if len(coordinator_ids) != 1:
            raise InteractiveEffectUnavailable("interactive effect is unavailable")
        for route in routes:
            expected = INTERACTIVE_EFFECT_SPECS.get(route.spec.kind)
            if expected != route.spec:
                raise InteractiveEffectUnavailable("interactive effect is unavailable")
        self._policy_effect_authorization_port = policy_effect_authorization_port
        self._broker = broker
        self._controller = controller
        self._routes = route_map
        self._coordinator_principal = OpaqueAuthorityRef(next(iter(coordinator_ids)))
        self._context_for_execute = context_for_execute
        self._assert_current_capture = assert_current_capture
        self._profile_id = profile_id
        self._activation_id = activation_id
        self._plan_digest = plan_digest
        self._security_epoch = security_epoch
        self._clock = clock
        self._resume_invocation_scope = resume_invocation_scope
        self._model_access_effect_validator = model_access_effect_validator

    def prepare_interactive_effect(
        self,
        command: InteractiveEffectPrepareCommand,
    ) -> InteractiveEffectStatus:
        """Persist an execute-only Broker snapshot after a signed prepare edge."""

        try:
            self._assert_current_capture()
            self._validate_outer_context(command.context, command.coordinator_principal)
            self._validate_presentation_owner(
                command.presentation_owner_principal_id,
                command.presentation_owner_session_id,
            )
            route = self._route(command.effect_kind)
            request = _json_mapping(command.payload, self._MAX_REQUEST_BYTES)
            prepared_result = _json_mapping(
                command.prepared_result,
                self._MAX_REQUEST_BYTES,
            )
            _reject_authority_fields(request, self._FORBIDDEN_AUTHORITY_FIELDS)
            execute_payload = _execute_payload(
                route.spec,
                request,
                prepared_result,
                context=command.context,
                now=self._clock(),
                model_access_effect_validator=self._model_access_effect_validator,
            )
            execute_context = self._context_for_execute(route, command.context)
            self._validate_execute_context(execute_context, route)
            if route.spec.kind == "workspace_task":
                self._validate_outer_context(
                    execute_context, route.coordinator_principal
                )
            prepared = self._broker.prepare(
                InvocationFrame(
                    contract_id=route.spec.execute_contract_id,
                    version_range=None,
                    operation_id=route.spec.execute_operation_id,
                    payload=execute_payload,
                ),
                execute_context,
            )
            if (
                prepared.binding.operation.contract_id
                != route.spec.execute_contract_id
                or prepared.binding.operation.operation_id
                != route.spec.execute_operation_id
                or prepared.binding.principal_ref != route.execute_target_principal
            ):
                raise InteractiveEffectUnavailable("interactive effect is unavailable")
            expires_at = self._clock() + self._EXPIRY_SECONDS
            if route.spec.kind == "workspace_task":
                frozen_payload = _json_mapping(
                    prepared.normalized_payload, self._MAX_REQUEST_BYTES
                )
                if frozen_payload != execute_payload:
                    raise InteractiveEffectUnavailable(
                        "interactive effect is unavailable"
                    )
                expires_at = min(
                    expires_at, execute_payload["task_plan"]["expires_at_ms"] / 1000
                )
                if expires_at <= self._clock():
                    raise InteractiveEffectUnavailable(
                        "interactive effect is unavailable"
                    )
            effect_scope = _effect_scope(
                route.execute_ceiling,
                request_digest=prepared.request_digest,
                invocation_owner_id=_invocation_owner_id(command.context),
                caller_session_id=execute_context.caller_session_id,
                plan_digest=execute_context.plan_digest,
            )
            if route.spec.kind == "chat_message_send":
                from core_runtime.owned_chat_message_approval_v4 import assert_chat_message_request_live
                assert_chat_message_request_live(request, command.context)
            if route.spec.kind == "file_create":
                from core_runtime.owned_file_approval_v4 import assert_file_request_live
                assert_file_request_live(request, command.context)
            policy_plan = None
            inheritance = getattr(command, "policy_inheritance", None)
            if inheritance is not None and inheritance.policy.mode != "ask":
                if route.spec.kind != "file_create" or self._policy_effect_authorization_port is None:
                    raise InteractiveEffectUnavailable("policy effect route is unavailable")
                policy_plan = self._policy_effect_authorization_port.capture_file_create_policy(
                    command=command, prepared=prepared, execute_context=execute_context,
                    effect_scope=effect_scope.to_dict(),
                    owned_guard=lambda: assert_file_request_live(request, command.context),
                )
                if policy_plan is None:
                    raise InteractiveEffectUnavailable("policy effect authorization unavailable")
            pending = self._controller.prepare(
                prepared=prepared,
                context=execute_context,
                effect_scope=effect_scope.to_dict(),
                invocation_owner_id=effect_scope.dimensions["invocation_owner_id"][0],
                presentation_owner_principal_id=(
                    command.presentation_owner_principal_id
                ),
                presentation_owner_session_id=command.presentation_owner_session_id,
                # This is deliberately derived after Broker.prepare.  The UI
                # therefore describes the same frozen execute payload and
                # request digest which become the durable PendingEffect, not
                # the browser's optional presentation copy.
                presentation_metadata=_presentation_metadata(
                    route.spec, prepared,
                    model_access_effect_validator=self._model_access_effect_validator,
                ),
                expires_at=expires_at,
                typed_confirmation_phrase="EXECUTE",
                correlation_id=command.correlation_id,
                policy_plan=policy_plan,
            )
            if route.spec.kind == "file_create":
                from core_runtime.owned_file_approval_v4 import bind_file_effect
                def cancel_file_effect() -> None:
                    self._controller.cancel_for_presentation(
                        effect_id=pending.effect_id,
                        presentation_owner_principal_id=command.presentation_owner_principal_id,
                        presentation_owner_session_id=command.presentation_owner_session_id,
                    )
                bind_file_effect(pending.effect_id, request, execute_context, cancel_file_effect)
            if route.spec.kind == "chat_message_send":
                from core_runtime.owned_chat_message_approval_v4 import bind_chat_message_effect
                def cancel_chat_message_effect() -> None:
                    self._controller.cancel_for_presentation(
                        effect_id=pending.effect_id,
                        presentation_owner_principal_id=command.presentation_owner_principal_id,
                        presentation_owner_session_id=command.presentation_owner_session_id,
                    )
                bind_chat_message_effect(pending.effect_id, request, execute_context, cancel_chat_message_effect, plan=execute_payload["plan"])
            return _port_status(pending)
        except InteractiveEffectUnavailable:
            raise
        except Exception as exc:
            raise InteractiveEffectUnavailable("interactive effect is unavailable") from exc

    def find_interactive_effect(
        self,
        query: InteractiveEffectLookupQuery,
    ) -> InteractiveEffectStatus:
        """Resolve only an owned receipt for the captured finite execute route."""

        try:
            self._assert_current_capture()
            self._validate_outer_context(query.context, query.coordinator_principal)
            self._validate_presentation_owner(
                query.presentation_owner_principal_id,
                query.presentation_owner_session_id,
            )
            route = self._route(query.effect_kind)
            return _port_status(self._controller.find_for_presentation(
                correlation_id=query.correlation_id,
                presentation_owner_principal_id=query.presentation_owner_principal_id,
                presentation_owner_session_id=query.presentation_owner_session_id,
                context=query.context,
                contract_id=route.spec.execute_contract_id,
                operation_id=route.spec.execute_operation_id,
                target_principal=route.execute_target_principal,
            ))
        except Exception as exc:
            raise InteractiveEffectUnavailable("interactive effect is unavailable") from exc

    def get_interactive_effect(
        self,
        query: InteractiveEffectOwnerQuery,
    ) -> InteractiveEffectStatus:
        """Return a redacted status only to its saved presentation owner."""

        try:
            self._assert_current_capture()
            self._validate_outer_context(query.context, query.coordinator_principal)
            self._validate_presentation_owner(
                query.presentation_owner_principal_id,
                query.presentation_owner_session_id,
            )
            return _port_status(
                self._controller.status_for_presentation(
                    effect_id=_effect_id(query.effect_id),
                    presentation_owner_principal_id=(
                        query.presentation_owner_principal_id
                    ),
                    presentation_owner_session_id=query.presentation_owner_session_id,
                )
            )
        except Exception as exc:
            raise InteractiveEffectUnavailable("interactive effect is unavailable") from exc

    def resume_interactive_effect(
        self,
        query: InteractiveEffectOwnerQuery,
    ) -> InteractiveEffectStatus:
        """Claim and resume an approved effect through the single existing Broker."""

        try:
            self._assert_current_capture()
            self._validate_outer_context(query.context, query.coordinator_principal)
            self._validate_presentation_owner(
                query.presentation_owner_principal_id,
                query.presentation_owner_session_id,
            )
            execution_guard = None
            operation = self._controller.operation_for_presentation(
                effect_id=_effect_id(query.effect_id),
                presentation_owner_principal_id=query.presentation_owner_principal_id,
                presentation_owner_session_id=query.presentation_owner_session_id,
            )
            if operation == ("tobkiri.service.chat.message.send.v1", "rumi_default_tools_pack.chat-message-send"):
                from core_runtime.owned_chat_message_approval_v4 import chat_message_effect_execution_guard
                execution_guard = chat_message_effect_execution_guard(query.effect_id, query.context)
            if operation == ("tobkiri.service.file.create.v1", "rumi_default_tools_pack.file-create"):
                from core_runtime.owned_file_approval_v4 import file_effect_execution_guard
                execution_guard = file_effect_execution_guard(query.effect_id, query.context)
            resume_kwargs: _EffectResumeKwargs = {}
            scope = query.invocation_scope
            if scope is None and operation == ("tobkiri.service.chat.message.send.v1", "rumi_default_tools_pack.chat-message-send"):
                raise PermissionError("current effect resume scope is unavailable")
            if scope is not None:
                from core_runtime.invocation_scope_v4 import CapturedInvocationScopeV4
                if (not isinstance(scope, CapturedInvocationScopeV4)
                        or scope.envelope.context is not query.context
                        or scope.envelope.target_principal != query.coordinator_principal
                        or (scope.envelope.contract_id, scope.envelope.operation_id) != (
                            "tobkiri.service.interactive-effect.v1", "interactive_effect.manage")):
                    raise PermissionError("current effect resume scope is invalid")
                scope.assert_current()
                from ecosystem.rumi_tool_broker_pack.runtime.chat_delivery import captured_delivery_ancestors
                ancestors = captured_delivery_ancestors(scope.parent, limit=13)
                incoming = any(
                    (ancestor.envelope.contract_id, ancestor.envelope.operation_id) == (
                        "tobkiri.action.chat.message.delivery.v1",
                        "rumi_turn_runtime_pack.chat-message-deliver",
                    )
                    for ancestor in ancestors
                )
                source_file = False
                if not incoming and operation == (
                    "tobkiri.service.file.create.v1", "rumi_default_tools_pack.file-create"
                ):
                    from core_runtime.owned_file_approval_v4 import file_effect_source_resume
                    source_file = file_effect_source_resume(query.effect_id, query.context, scope)
                if operation == ("tobkiri.service.chat.message.send.v1", "rumi_default_tools_pack.chat-message-send") or incoming or source_file:
                    resume_scope_factory = self._resume_invocation_scope
                    if resume_scope_factory is None:
                        raise PermissionError("live effect resume scope is unavailable")
                    resume_kwargs = {"synchronous_dispatch": True,
                        "dispatch_scope": lambda context: resume_scope_factory(scope, context)}
            return _port_status(
                self._controller.resume_for_presentation(
                    effect_id=_effect_id(query.effect_id),
                    presentation_owner_principal_id=(
                        query.presentation_owner_principal_id
                    ),
                    presentation_owner_session_id=query.presentation_owner_session_id,
                    broker=self._broker,
                    policy_inheritance=getattr(query, "policy_inheritance", None),
                    wall_clock=self._clock,
                    execution_guard=execution_guard,
                    **resume_kwargs,
                )
            )
        except Exception as exc:
            raise InteractiveEffectUnavailable("interactive effect is unavailable") from exc

    def cancel_interactive_effect(
        self,
        query: InteractiveEffectOwnerQuery,
    ) -> InteractiveEffectStatus:
        """Cancel an owned effect; post-dispatch cancellation is ambiguous."""

        try:
            self._assert_current_capture()
            self._validate_outer_context(query.context, query.coordinator_principal)
            self._validate_presentation_owner(
                query.presentation_owner_principal_id,
                query.presentation_owner_session_id,
            )
            return _port_status(
                self._controller.cancel_for_presentation(
                    effect_id=_effect_id(query.effect_id),
                    presentation_owner_principal_id=(
                        query.presentation_owner_principal_id
                    ),
                    presentation_owner_session_id=query.presentation_owner_session_id,
                )
            )
        except Exception as exc:
            raise InteractiveEffectUnavailable("interactive effect is unavailable") from exc

    def _route(self, effect_kind: str) -> CapturedInteractiveEffectRoute:
        if not isinstance(effect_kind, str):
            raise InteractiveEffectUnavailable("interactive effect is unavailable")
        route = self._routes.get(effect_kind)
        if route is None:
            raise InteractiveEffectUnavailable("interactive effect is unavailable")
        return route

    def _validate_outer_context(
        self,
        context: RequestContext,
        coordinator_principal: OpaqueAuthorityRef,
    ) -> None:
        if (
            not isinstance(context, RequestContext)
            or coordinator_principal != self._coordinator_principal
            or context.profile_id != self._profile_id
            or context.activation_id != self._activation_id
            or context.plan_digest != self._plan_digest
            or context.security_epoch != self._security_epoch
            or not context.caller_session_id
        ):
            raise InteractiveEffectUnavailable("interactive effect is unavailable")

    @staticmethod
    def _validate_presentation_owner(principal_id: str, session_id: str) -> None:
        """Reject missing Host-origin ownership without exposing its values."""

        if not principal_id or not session_id:
            raise InteractiveEffectUnavailable("interactive effect is unavailable")

    @staticmethod
    def _validate_execute_context(
        context: RequestContext,
        route: CapturedInteractiveEffectRoute,
    ) -> None:
        if (
            context.caller_principal != route.coordinator_principal
            or context.plan_digest == ""
            or context.delegation_chain
        ):
            raise InteractiveEffectUnavailable("interactive effect is unavailable")


def _execute_payload(
    spec: InteractiveEffectSpec,
    request: Mapping[str, Any],
    prepared_result: Mapping[str, Any],
    *,
    context: RequestContext | None = None,
    now: float | None = None,
    model_access_effect_validator: ModelAccessEffectValidator | None = None,
) -> dict[str, Any]:
    """Turn a Provider-produced prepare result into one fixed execute payload."""

    if spec.kind == "chat_message_send":
        from tobkiri_protocol.chat_message_v1 import validate_execute_payload
        try:
            return validate_execute_payload(request, prepared_result)
        except (TypeError, ValueError, KeyError, PermissionError) as exc:
            raise InteractiveEffectUnavailable("interactive effect is unavailable") from exc
    if spec.kind == "file_create":
        from tobkiri_protocol.file_create_v1 import validate_execute_payload
        try:
            return validate_execute_payload(request, prepared_result)
        except (TypeError, ValueError, KeyError, PermissionError) as exc:
            raise InteractiveEffectUnavailable("interactive effect is unavailable") from exc
    if spec.kind == "workspace_task":
        try:
            return workspace_task_payload(
                request,
                prepared_result,
                context=context,
                now=time.time() if now is None else now,
            )
        except (TypeError, ValueError, KeyError) as exc:
            raise InteractiveEffectUnavailable(
                "interactive effect is unavailable"
            ) from exc
    if spec.kind == "workspace_mount":
        workspace_plan = _json_mapping(prepared_result, HostInteractiveEffectService._MAX_REQUEST_BYTES)
        try:
            validate_project_plan(request, workspace_plan)
        except (TypeError, ValueError, KeyError, PermissionError) as exc:
            raise InteractiveEffectUnavailable("interactive effect is unavailable") from exc
        return {"request": dict(request), "plan": workspace_plan}
    if spec.kind == "mcp_connect":
        mcp_plan = _json_mapping(prepared_result, HostInteractiveEffectService._MAX_REQUEST_BYTES)
        if (
            mcp_plan.get("version") != "tobkiri.mcp.connection-plan.v1"
            or mcp_plan.get("request_digest") != canonical_digest(dict(request))
        ):
            raise InteractiveEffectUnavailable("interactive effect is unavailable")
        return {"request": dict(request), "plan": mcp_plan}
    if spec.kind == "provider_model_access":
        try:
            model_plan = _json_mapping(
                prepared_result, HostInteractiveEffectService._MAX_REQUEST_BYTES,
            )
            if model_access_effect_validator is not None and (
                model_access_effect_validator(request, model_plan)
            ):
                return {"request": dict(request), "plan": model_plan}
            from core_runtime.provider_model_access_effect import (
                model_access_execute_payload,
            )
            return model_access_execute_payload(request, model_plan)
        except (ValueError, TypeError) as exc:
            raise InteractiveEffectUnavailable(
                "interactive effect is unavailable"
            ) from exc
    if spec.kind == "provider_configure":
        configuration_plan = _json_mapping(prepared_result, HostInteractiveEffectService._MAX_REQUEST_BYTES)
        if (
            set(configuration_plan) - {"generation_budget"} != {
                "profile_id", "provider_instance_id", "adapter_id", "endpoint",
                "expected_revision", "request_digest",
                *({"credential_scopes"} if "capabilities" in request else set()),
            }
            or configuration_plan.get("request_digest") != canonical_digest(dict(request))
            or type(configuration_plan.get("expected_revision")) is not int
            or configuration_plan["expected_revision"] < 0
        ):
            raise InteractiveEffectUnavailable("interactive effect is unavailable")
        if "generation_budget" in configuration_plan:
            from core_runtime.generation_transport_budget import GenerationBudgetPolicy
            try:
                GenerationBudgetPolicy(**configuration_plan["generation_budget"])
            except Exception:
                raise InteractiveEffectUnavailable("interactive effect is unavailable") from None
        if "capabilities" in request:
            capabilities = request["capabilities"]
            scopes = configuration_plan.get("credential_scopes")
            if (
                not isinstance(capabilities, list) or not 0 < len(capabilities) <= 16
                or any(not isinstance(item, str) or not item or len(item) > 128 for item in capabilities)
                or len(set(capabilities)) != len(capabilities)
                or scopes != sorted(capabilities)
            ):
                raise InteractiveEffectUnavailable("interactive effect is unavailable")
        return {"request": dict(request), "plan": configuration_plan}
    if spec.kind == "shell_execute":
        plan = prepared_result.get("redacted_plan")
        digest = prepared_result.get("plan_digest")
        if (
            prepared_result.get("executed") is not False
            or not isinstance(plan, Mapping)
            or not _is_digest(digest)
        ):
            raise InteractiveEffectUnavailable("interactive effect is unavailable")
        return {
            "redacted_plan": _json_mapping(plan, HostInteractiveEffectService._MAX_REQUEST_BYTES),
            "plan_digest": digest,
            "arguments": dict(request),
        }
    if spec.kind in {"git_commit", "git_restore"}:
        plan = _sealed_git_plan(prepared_result, spec.prepare_operation_id)
        return _git_execute_payload(plan)
    if spec.kind == "git_apply_patch":
        patch = request.get("patch")
        if not isinstance(patch, str):
            raise InteractiveEffectUnavailable("interactive effect is unavailable")
        return {
            **_git_execute_payload(
                _sealed_git_plan(prepared_result, spec.prepare_operation_id)
            ),
            "patch": patch,
        }
    if spec.kind == "git_push":
        plan = prepared_result.get("plan")
        digest = prepared_result.get("plan_digest")
        if not isinstance(plan, Mapping) or not _is_digest(digest):
            raise InteractiveEffectUnavailable("interactive effect is unavailable")
        frozen_plan = _json_mapping(plan, HostInteractiveEffectService._MAX_REQUEST_BYTES)
        if canonical_digest(frozen_plan) != digest:
            raise InteractiveEffectUnavailable("interactive effect is unavailable")
        return {"plan": frozen_plan, "plan_digest": digest}
    raise InteractiveEffectUnavailable("interactive effect is unavailable")


def _sealed_git_plan(
    prepared_result: Mapping[str, Any],
    expected_operation: str,
) -> dict[str, Any]:
    """Validate a Git prepare response before preserving it as execute input."""

    plan = _json_mapping(prepared_result, HostInteractiveEffectService._MAX_REQUEST_BYTES)
    digest = plan.get("plan_digest")
    operation_owner, separator, operation_name = expected_operation.rpartition(".")
    if (
        not separator
        or not operation_owner
        or not operation_name.endswith("-prepare")
    ):
        raise InteractiveEffectUnavailable("interactive effect is unavailable")
    expected_plan_operation = operation_name.removesuffix("-prepare")
    if (
        not _is_digest(digest)
        or plan.get("plan_version") != "tobkiri.git-write.plan.v4"
        or plan.get("operation") != expected_plan_operation
    ):
        raise InteractiveEffectUnavailable("interactive effect is unavailable")
    canonical = dict(plan)
    supplied_digest = str(canonical.pop("plan_digest"))
    if canonical_digest(canonical) != supplied_digest:
        raise InteractiveEffectUnavailable("interactive effect is unavailable")
    return plan


def _git_execute_payload(plan: Mapping[str, Any]) -> dict[str, Any]:
    """Carry only the profile/workspace bindings required by Git execution."""

    profile_id = plan.get("profile_id")
    workspace_id = plan.get("workspace_id")
    if not isinstance(profile_id, str) or not isinstance(workspace_id, str):
        raise InteractiveEffectUnavailable("interactive effect is unavailable")
    return {
        "plan": dict(plan),
        "profile_id": profile_id,
        "workspace_id": workspace_id,
    }


def _effect_scope(
    ceiling: AuthorityScope,
    *,
    request_digest: str,
    invocation_owner_id: str,
    caller_session_id: str,
    plan_digest: str,
) -> AuthorityScope:
    """Add exact future-invocation dimensions without widening a signed ceiling."""

    dimensions = dict(ceiling.dimensions)
    dimensions.update(
        {
            "invocation_owner_id": (invocation_owner_id,),
            "caller_session_id": (caller_session_id,),
            "plan_digest": (plan_digest,),
        }
    )
    scope = AuthorityScope(
        capability=ceiling.capability,
        semantics_digest=ceiling.semantics_digest,
        dimensions=dimensions,
        quotas=dict(ceiling.quotas),
        exact_request_digest=request_digest,
        opaque=ceiling.opaque,
    )
    if not scope.is_subset_of(ceiling):
        raise InteractiveEffectUnavailable("interactive effect is unavailable")
    return scope


_MAX_PRESENTATION_ITEMS = 48
_MAX_PRESENTATION_TEXT = 1_600
_MAX_PRESENTATION_VALUE = 512
_REDACTED = "[REDACTED]"
_SECRET_ASSIGNMENT = re.compile(
    r"(?i)\b(?:api[_-]?key|authorization|credential|password|secret|token)"
    r"\b\s*(?:=|:)\s*(?:bearer\s+)?[^\s,;]+"
)
_URL_CREDENTIAL = re.compile(r"(://[^/\s:@]+:)[^@/\s]+@")
_OPAQUE_SECRET = re.compile(
    r"(?i)^(?:gh[pousr]_[a-z0-9_]+|sk-[a-z0-9_-]+|pk-[a-z0-9_-]+|"
    r"xox[baprs]-[a-z0-9-]+|akia[0-9a-z]{16})$"
)
_SECRET_ARGUMENT_NAMES = frozenset(
    {
        "api-key",
        "apikey",
        "authorization",
        "credential",
        "cookie",
        "header",
        "password",
        "secret",
        "token",
    }
)


def _presentation_metadata(
    spec: InteractiveEffectSpec,
    prepared: PreparedInvocation,
    *,
    model_access_effect_validator: ModelAccessEffectValidator | None = None,
) -> Mapping[str, str]:
    """Build bounded, redacted approval copy from one Host-prepared effect.

    ``PreparedInvocation`` is the Host's immutable pre-dispatch snapshot.  Its
    request digest, normalized execute payload, and the eventual approval
    request all participate in the durable PendingEffect/approval bindings.
    This function intentionally never accepts browser presentation text.
    """

    if not _is_digest(prepared.request_digest):
        raise InteractiveEffectUnavailable("interactive effect is unavailable")
    payload = _json_mapping(
        prepared.normalized_payload,
        HostInteractiveEffectService._MAX_REQUEST_BYTES,
    )
    if spec.kind == "chat_message_send":
        from tobkiri_protocol.chat_message_v1 import validate_execute_payload
        try:
            bound = validate_execute_payload(payload["request"], payload["plan"])
        except (TypeError, ValueError, KeyError, PermissionError) as exc:
            raise InteractiveEffectUnavailable("interactive effect is unavailable") from exc
        from tobkiri_protocol.chat_message_v1 import approval_metadata
        try:
            return approval_metadata(bound["request"], bound["plan"])
        except (TypeError, ValueError, KeyError, PermissionError) as exc:
            raise InteractiveEffectUnavailable("interactive effect is unavailable") from exc
    if spec.kind == "workspace_task":
        try:
            task_plan = workspace_task_snapshot(payload)
        except (TypeError, ValueError, KeyError) as exc:
            raise InteractiveEffectUnavailable(
                "interactive effect is unavailable"
            ) from exc
        return _presentation(
            action="Run workspace container task",
            summary="Run the prepared container task in its captured workspace.",
            detail=(
                f"Workspace: {_display_text(task_plan['workspace_id'])}\n"
                f"Image: {_display_text(task_plan['image_reference'])}\n"
                f"argv: {_display_argv(task_plan['argv'])}\n"
                f"Timeout: {task_plan['timeout_seconds']} seconds"
            ),
        )
    if spec.kind == "workspace_mount":
        plan, request = payload.get("plan"), payload.get("request")
        if not isinstance(plan, Mapping) or not isinstance(request, Mapping):
            raise InteractiveEffectUnavailable("interactive effect is unavailable")
        _execute_payload(spec, request, plan)
        return project_mount_presentation(
            request, plan,
            # Redact credentials without truncating any selected folder name.
            redact=lambda value: _display_text(value, max_length=max(512, len(value))),
        )
    if spec.kind == "mcp_connect":
        plan, request = payload.get("plan"), payload.get("request")
        if not isinstance(plan, Mapping) or not isinstance(request, Mapping):
            raise InteractiveEffectUnavailable("interactive effect is unavailable")
        _execute_payload(spec, request, plan)
        executable, workspace = plan.get("executable"), plan.get("workspace")
        tools = request.get("allowed_tools")
        if (
            not isinstance(executable, Mapping) or not isinstance(workspace, Mapping)
            or not isinstance(tools, list) or not 0 < len(tools) <= 64
        ):
            raise InteractiveEffectUnavailable("interactive effect is unavailable")
        return _presentation(
            action="Connect MCP server",
            summary="Start the prepared local MCP server for this session.",
            detail=(
                f"Server: {_display_text(_required_text(request.get('server_id')))}\n"
                f"Executable: {_display_text(_required_text(executable.get('path')))}\n"
                f"Workspace: {_display_text(_required_text(workspace.get('id')))}\n"
                "Tools: " + ", ".join(_display_text(_required_text(tool)) for tool in tools)
                + f"\nArguments and environment: {_REDACTED}"
            ),
        )
    if spec.kind == "provider_model_access":
        plan = payload.get("plan")
        request = payload.get("request")
        if not isinstance(plan, Mapping) or not isinstance(request, Mapping):
            raise InteractiveEffectUnavailable("interactive effect is unavailable")
        _execute_payload(
            spec, request, plan,
            model_access_effect_validator=model_access_effect_validator,
        )
        policy = plan["model_access"]
        if policy.get("mode") == "all":
            models = "すべてのモデル"
        elif policy.get("mode") == "explicit" and isinstance(
            policy.get("model_ids"), list
        ):
            ids = policy["model_ids"]
            models = (
                ", ".join(_display_text(_required_text(value)) for value in ids)
                if ids
                else "モデルを許可しない"
            )
        else:
            raise InteractiveEffectUnavailable("interactive effect is unavailable")
        return _presentation(
            action="モデル許可設定を保存",
            summary="選択したAPI接続で使用できるモデルを変更します。",
            detail=f"接続: {_display_text(_required_text(plan['provider_instance_id']))}\nモデル: {models}"
            + (
                "\nProvider公式の条件: "
                + _display_text(
                    json.dumps(
                        policy["native_filters"], ensure_ascii=False, sort_keys=True
                    )
                )
                if policy.get("native_filters")
                else ""
            ),
        )
    if spec.kind == "provider_configure":
        plan = payload.get("plan")
        request = payload.get("request")
        if not isinstance(plan, Mapping) or not isinstance(request, Mapping):
            raise InteractiveEffectUnavailable("interactive effect is unavailable")
        _execute_payload(spec, request, plan)
        # Never render the request, key, request digest, or arbitrary metadata.
        local = plan["adapter_id"] == "local-openai-compatible"
        key_detail = "API key is not required." if local else f"Credential: {_REDACTED}"
        budget_detail = ""
        budget_summary = ""
        if "generation_budget" in plan:
            budget = plan["generation_budget"]
            prompt_price = budget.get("max_prompt_price_microusd_per_million", 0)
            completion_price = budget.get("max_completion_price_microusd_per_million", 0)
            external_limit = budget.get("external_key_limit_microusd", 0)
            price_detail = (
                "\nMaximum prompt/completion price: 0/0; fallback disabled."
                if prompt_price == completion_price == 0
                else (
                    "\nMaximum prompt/completion price per million tokens: "
                    f"${prompt_price / 1_000_000:g}/${completion_price / 1_000_000:g}; "
                    "fallback disabled."
                )
            )
            reasoning_detail = (
                "\nReasoning effort: low/medium/high, within the same output limit."
                if budget["model"] == "stepfun/step-5-preview"
                and prompt_price == 1_000_000
                and completion_price == 2_700_000
                else ""
            )
            budget_detail = (
                f"\nGeneration requests over credential lifetime: {budget['max_requests']}"
                f"\nModel: {budget['model']}"
                f"\nMaximum output tokens: {budget['max_output_tokens']}"
                f"{price_detail}"
                f"{reasoning_detail}"
                "\nRestart, retry and continuation retain the same consumed budget."
            )
            if external_limit:
                budget_summary = (
                    f"\nUser-declared external key spending limit: "
                    f"${external_limit / 1_000_000:g} total, including prior spend."
                    "\nThe provider enforces this limit; Tobkiri has not verified it "
                    "and does not maintain a USD spending ledger."
                )
        return _presentation(
            action="Configure Provider connection",
            summary=(
                "Connect a local model server without an API key."
                if local
                else "Store an encrypted API key and update the Provider connection."
            ) + budget_summary,
            detail=(
                f"Provider: {plan['provider_instance_id']}\n"
                f"Profile: {plan['profile_id']}\n"
                f"Protocol: {plan['adapter_id']}\n"
                f"Endpoint: {plan['endpoint']}\n"
                "Credential scopes: "
                + (", ".join(plan["credential_scopes"]) if "credential_scopes" in plan
                   else "text generation and streaming")
                + f"\n{key_detail}{budget_detail}"
            ),
        )
    if spec.kind == "file_create":
        from tobkiri_protocol.file_create_v1 import validate_execute_payload
        request, plan = payload.get("request"), payload.get("plan")
        if not isinstance(request, Mapping) or not isinstance(plan, Mapping):
            raise InteractiveEffectUnavailable("interactive effect is unavailable")
        validate_execute_payload(request, plan)
        return _presentation(
            action="Create workspace file",
            summary="Create one new file in the selected workspace.",
            detail=(
                f"Workspace root: {_display_text(str(plan['canonical_root']))}\n"
                f"Path: {_display_text(str(plan['path']))}\n"
                f"Content: {plan['content_digest']}\n"
                f"Size: {plan['byte_count']} bytes; existing files are preserved."
            ),
        )
    if spec.kind == "shell_execute":
        return _shell_presentation(payload)
    if spec.kind == "git_commit":
        return _git_commit_presentation(payload, spec)
    if spec.kind == "git_restore":
        return _git_restore_presentation(payload, spec)
    if spec.kind == "git_apply_patch":
        return _git_patch_presentation(payload, spec)
    if spec.kind == "git_push":
        return _git_push_presentation(payload)
    raise InteractiveEffectUnavailable("interactive effect is unavailable")


def _shell_presentation(payload: Mapping[str, Any]) -> Mapping[str, str]:
    """Describe only the safe command and working directory for a terminal run."""

    arguments = payload.get("arguments")
    redacted_plan = payload.get("redacted_plan")
    if (
        not isinstance(arguments, Mapping)
        or not isinstance(redacted_plan, Mapping)
        or not _is_digest(payload.get("plan_digest"))
    ):
        raise InteractiveEffectUnavailable("interactive effect is unavailable")
    argv = _terminal_argv(arguments.get("command"))
    cwd = _display_text(_required_text(arguments.get("cwd") or "."))
    return _presentation(
        action="Run local terminal command",
        summary="Run the prepared local terminal command.",
        detail=f"argv: {_display_argv(argv)}\ncwd: {cwd}",
    )


def _git_commit_presentation(
    payload: Mapping[str, Any],
    spec: InteractiveEffectSpec,
) -> Mapping[str, str]:
    """Describe a sealed commit message and its prepared repository scope."""

    plan = _prepared_git_plan(payload, spec)
    message = _display_text(_required_text(plan.get("message")))
    repository = _display_text(_required_text(plan.get("repository_root")))
    branch = _display_text(_required_text(plan.get("expected_head_ref")))
    index_tree = _display_git_object_id(plan.get("expected_index_tree"))
    return _presentation(
        action="Create Git commit",
        summary="Create the prepared local Git commit.",
        detail=(
            f"message: {message}\nrepository: {repository}\nbranch: {branch}\n"
            f"staged tree: {index_tree}"
        ),
    )


def _git_restore_presentation(
    payload: Mapping[str, Any],
    spec: InteractiveEffectSpec,
) -> Mapping[str, str]:
    """Describe the sealed working-tree restore paths and file-mode effects."""

    plan = _prepared_git_plan(payload, spec)
    paths = _prepared_paths(plan.get("paths"))
    source_tree = _display_text(_required_text(plan.get("source_tree")))
    modes = _restore_modes(plan.get("targets"))
    return _presentation(
        action="Restore Git paths",
        summary=f"Restore {len(paths)} prepared working-tree path(s).",
        detail=(
            f"paths: {_display_paths(paths)}\n"
            f"restore mode: working tree from prepared tree {source_tree}\n"
            f"file modes: {modes}"
        ),
    )


def _git_patch_presentation(
    payload: Mapping[str, Any],
    spec: InteractiveEffectSpec,
) -> Mapping[str, str]:
    """Describe the sealed patch only by digest and affected paths."""

    plan = _prepared_git_plan(payload, spec)
    paths = _prepared_paths(plan.get("paths"))
    patch_digest = _required_sha256_hex(plan.get("stdin_sha256"))
    return _presentation(
        action="Apply Git patch",
        summary=f"Apply a prepared patch to {len(paths)} path(s).",
        detail=(
            f"patch: sha256:{patch_digest}\n"
            f"paths: {_display_paths(paths)}"
        ),
    )


def _git_push_presentation(payload: Mapping[str, Any]) -> Mapping[str, str]:
    """Describe a sealed push without exposing its URL or credential routing."""

    plan = _prepared_push_plan(payload)
    remote = _display_text(_required_text(plan.get("remote_name")))
    remote_host = _display_text(_required_text(plan.get("remote_host")))
    destination_ref = _display_text(_required_text(plan.get("destination_ref")))
    lease = plan.get("force_with_lease")
    if not isinstance(lease, Mapping):
        raise InteractiveEffectUnavailable("interactive effect is unavailable")
    lease_mode = _display_text(_required_text(lease.get("mode")))
    lease_target = _display_text(_required_text(lease.get("argument")))
    allow_non_fast_forward = lease.get("allow_non_fast_forward")
    if not isinstance(allow_non_fast_forward, bool):
        raise InteractiveEffectUnavailable("interactive effect is unavailable")
    fast_forward_only = "no" if allow_non_fast_forward else "yes"
    destructive_notice = (
        "WARNING: non-fast-forward push may overwrite remote history."
        if allow_non_fast_forward
        else "non-fast-forward updates: not permitted"
    )
    return _presentation(
        action="Push Git branch",
        summary="Push the prepared Git branch to its configured remote.",
        detail=(
            f"remote: {remote} ({remote_host})\n"
            f"ref: {destination_ref}\n"
            f"lease target: {lease_target}\n"
            f"lease mode: {lease_mode}\n"
            f"fast-forward only: {fast_forward_only}\n"
            f"{destructive_notice}"
        ),
    )


def _presentation(*, action: str, summary: str, detail: str) -> Mapping[str, str]:
    """Return the finite display shape accepted by the Host approval record."""

    metadata = {
        "action": _display_text(action),
        "summary": _display_text(summary),
        "detail": _display_text(detail, max_length=_MAX_PRESENTATION_TEXT),
        "confirmation_phrase": "EXECUTE",
    }
    if any(not value for value in metadata.values()):
        raise InteractiveEffectUnavailable("interactive effect is unavailable")
    return metadata


def _prepared_git_plan(
    payload: Mapping[str, Any],
    spec: InteractiveEffectSpec,
) -> Mapping[str, Any]:
    """Revalidate the sealed Git plan carried by the exact execute snapshot."""

    plan = payload.get("plan")
    if not isinstance(plan, Mapping):
        raise InteractiveEffectUnavailable("interactive effect is unavailable")
    sealed = _sealed_git_plan(plan, spec.prepare_operation_id)
    profile_id = _required_text(payload.get("profile_id"))
    workspace_id = _required_text(payload.get("workspace_id"))
    if (
        profile_id != sealed.get("profile_id")
        or workspace_id != sealed.get("workspace_id")
    ):
        raise InteractiveEffectUnavailable("interactive effect is unavailable")
    return sealed


def _prepared_push_plan(payload: Mapping[str, Any]) -> Mapping[str, Any]:
    """Revalidate the sealed push plan carried by the exact execute snapshot."""

    plan = payload.get("plan")
    digest = payload.get("plan_digest")
    if not isinstance(plan, Mapping) or not _is_digest(digest):
        raise InteractiveEffectUnavailable("interactive effect is unavailable")
    frozen = _json_mapping(plan, HostInteractiveEffectService._MAX_REQUEST_BYTES)
    if canonical_digest(frozen) != digest:
        raise InteractiveEffectUnavailable("interactive effect is unavailable")
    return frozen


def _terminal_argv(value: object) -> list[str]:
    """Normalize the V4 terminal command exactly as the Host provider does."""

    if isinstance(value, list):
        if not value or any(
            not isinstance(item, str) or "\x00" in item for item in value
        ):
            raise InteractiveEffectUnavailable("interactive effect is unavailable")
        return list(value)
    if not isinstance(value, str) or not value or "\x00" in value:
        raise InteractiveEffectUnavailable("interactive effect is unavailable")
    try:
        argv = shlex.split(value, posix=sys.platform != "win32")
    except ValueError as exc:
        raise InteractiveEffectUnavailable("interactive effect is unavailable") from exc
    if not argv or any("\x00" in item for item in argv):
        raise InteractiveEffectUnavailable("interactive effect is unavailable")
    return argv


def _prepared_paths(value: object) -> list[str]:
    """Validate a finite prepared path set without retaining patch bytes."""

    if (
        not isinstance(value, list)
        or not value
        or len(value) > HostInteractiveEffectService._MAX_REQUEST_BYTES
        or any(not isinstance(item, str) or not item for item in value)
    ):
        raise InteractiveEffectUnavailable("interactive effect is unavailable")
    return list(value)


def _restore_modes(value: object) -> str:
    """Summarize only the bounded file mode classes in a restore plan."""

    if not isinstance(value, list) or not value:
        raise InteractiveEffectUnavailable("interactive effect is unavailable")
    modes: set[str] = set()
    for target in value:
        if not isinstance(target, Mapping):
            raise InteractiveEffectUnavailable("interactive effect is unavailable")
        mode = target.get("mode")
        if (
            not isinstance(mode, str)
            or mode not in {"", "100644", "100755", "120000"}
        ):
            raise InteractiveEffectUnavailable("interactive effect is unavailable")
        modes.add(mode or "deleted")
    return ", ".join(sorted(modes))


def _required_text(value: object) -> str:
    """Return one bounded display source string or fail closed."""

    if not isinstance(value, str) or not value or "\x00" in value:
        raise InteractiveEffectUnavailable("interactive effect is unavailable")
    return value


def _required_sha256_hex(value: object) -> str:
    """Validate the raw SHA-256 representation used by Git patch plans."""

    if (
        not isinstance(value, str)
        or len(value) != 64
        or any(character not in "0123456789abcdef" for character in value)
    ):
        raise InteractiveEffectUnavailable("interactive effect is unavailable")
    return value


def _display_git_object_id(value: object) -> str:
    """Return one prepared Git object identity, never a mutable path or payload."""

    if (
        not isinstance(value, str)
        or len(value) not in {40, 64}
        or any(character not in "0123456789abcdef" for character in value)
    ):
        raise InteractiveEffectUnavailable("interactive effect is unavailable")
    return value


def _display_argv(argv: list[str]) -> str:
    """Return a bounded JSON argv projection while redacting secret values."""

    values: list[str] = []
    redact_next = False
    for index, item in enumerate(argv):
        if index >= _MAX_PRESENTATION_ITEMS:
            values.append(f"[{len(argv) - index} additional argv entries omitted]")
            break
        if redact_next:
            values.append(_REDACTED)
            redact_next = False
            continue
        values.append(_display_text(item, max_length=_MAX_PRESENTATION_VALUE))
        redact_next = _secret_argument_consumes_next(item)
    return _display_text(
        json.dumps(values, ensure_ascii=False),
        max_length=_MAX_PRESENTATION_TEXT,
    )


def _display_paths(paths: list[str]) -> str:
    """Return a finite path listing which cannot overflow approval metadata."""

    visible = [
        _display_text(path, max_length=_MAX_PRESENTATION_VALUE)
        for path in paths[:_MAX_PRESENTATION_ITEMS]
    ]
    if len(paths) > _MAX_PRESENTATION_ITEMS:
        visible.append(
            f"[{len(paths) - _MAX_PRESENTATION_ITEMS} additional paths omitted]"
        )
    return _display_text(
        ", ".join(visible),
        max_length=_MAX_PRESENTATION_TEXT,
    )


def _display_text(value: str, *, max_length: int = _MAX_PRESENTATION_VALUE) -> str:
    """Redact likely credential material before applying a hard display bound."""

    if max_length < 32:
        raise InteractiveEffectUnavailable("interactive effect is unavailable")
    redacted = _SECRET_ASSIGNMENT.sub(_REDACTED, value)
    redacted = _URL_CREDENTIAL.sub(r"\1" + _REDACTED + "@", redacted)
    if _OPAQUE_SECRET.fullmatch(redacted):
        redacted = _REDACTED
    if len(redacted) <= max_length:
        return redacted
    digest = canonical_digest(redacted).removeprefix("sha256:")
    return f"{redacted[: max_length - 96]}… [truncated sha256:{digest}]"


def _secret_argument_consumes_next(value: str) -> bool:
    """Recognize common CLI forms whose following argv item is credential data."""

    normalized = value.strip().lstrip("-").casefold()
    if "=" in normalized:
        return False
    return normalized in _SECRET_ARGUMENT_NAMES or value in {"-H", "-u"}


def _invocation_owner_id(context: RequestContext) -> str:
    """Create an immutable Host-originated owner identifier for one effect."""

    return "interactive-effect-owner." + canonical_digest(
        {
            "outer_request_id": context.request_id,
            "outer_trace_id": context.trace_id,
            "nonce": secrets.token_hex(16),
        }
    ).removeprefix("sha256:")


def _port_status(status: PendingEffectStatus) -> InteractiveEffectStatus:
    """Strip Host revision and all non-presentation state from a status view."""

    return InteractiveEffectStatus(
        effect_id=status.effect_id,
        approval_request_id=status.approval_request_id,
        state=status.state.value,
        expires_at=status.expires_at,
        redacted_metadata={
            **status.presentation_metadata,
            **({"workspace_ids": list(status.workspace_ids)} if status.workspace_ids else {}),
        },
    )


def _json_mapping(value: Mapping[str, Any], max_bytes: int) -> dict[str, Any]:
    """Deep-copy a bounded JSON object before it crosses a Host boundary."""

    if not isinstance(value, Mapping):
        raise InteractiveEffectUnavailable("interactive effect is unavailable")
    try:
        encoded = json.dumps(
            _mutable_json_value(value),
            sort_keys=True,
            separators=(",", ":"),
            allow_nan=False,
        ).encode("utf-8")
        if len(encoded) > max_bytes:
            raise ValueError("payload too large")
        parsed = json.loads(encoded.decode("utf-8"))
    except Exception as exc:
        raise InteractiveEffectUnavailable("interactive effect is unavailable") from exc
    if not isinstance(parsed, dict):
        raise InteractiveEffectUnavailable("interactive effect is unavailable")
    return parsed


def _mutable_json_value(value: object) -> object:
    """Thaw nested immutable Host snapshots without changing JSON values."""

    if isinstance(value, Mapping):
        return {key: _mutable_json_value(item) for key, item in value.items()}
    if isinstance(value, (list, tuple)):
        return [_mutable_json_value(item) for item in value]
    return value


def _reject_authority_fields(value: object, forbidden: frozenset[str]) -> None:
    """Reject client authority claims anywhere in an untrusted UI request."""

    if isinstance(value, Mapping):
        for key, item in value.items():
            if not isinstance(key, str) or key.casefold() in forbidden:
                raise InteractiveEffectUnavailable("interactive effect is unavailable")
            _reject_authority_fields(item, forbidden)
    elif isinstance(value, list):
        for item in value:
            _reject_authority_fields(item, forbidden)


def _effect_id(value: str) -> str:
    """Validate an opaque pending-effect identifier without treating it as auth."""

    if not isinstance(value, str) or not value or len(value) > 255:
        raise InteractiveEffectUnavailable("interactive effect is unavailable")
    return value


def _is_digest(value: object) -> bool:
    """Recognize a canonical SHA-256 value without accepting aliases."""

    return (
        isinstance(value, str)
        and len(value) == 71
        and value.startswith("sha256:")
        and all(character in "0123456789abcdef" for character in value[7:])
    )


__all__ = [
    "CapturedInteractiveEffectRoute",
    "HostInteractiveEffectService",
    "INTERACTIVE_EFFECT_COORDINATOR_CONTRACT_ID",
    "INTERACTIVE_EFFECT_COORDINATOR_OPERATION_ID",
    "INTERACTIVE_EFFECT_SPECS",
    "InteractiveEffectSpec",
    "InteractiveEffectUnavailable",
]
