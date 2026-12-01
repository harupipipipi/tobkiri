"""Launcher-private IPC for the original Host's local owner operations."""

from __future__ import annotations

import base64
import binascii
import codecs
import ctypes
import json
import math
import os
import re
import socket
import struct
import sys
import time
from collections.abc import Callable, Collection, Iterator, Mapping
from contextlib import contextmanager
from dataclasses import dataclass, replace
from functools import lru_cache, partial
from types import MappingProxyType
from typing import Any, ClassVar, Literal, overload

from core_runtime.host_provider_backend_v4 import HostPublicationUnconfirmed
from core_runtime.process_identity import process_start_identity
from core_runtime.provider_prepare_native_v4 import (
    MINIMUM_PREPARE_MEMORY,
    PUBLIC_PREPARE_SOURCE_ERRORS,
    NativeProviderPrepareBorrow,
    NativeProviderPreparePlanner,
    NativeProviderRegistryRequiresLegacyRead,
)
from core_runtime.conversation_title_native_v4 import (
    NativeConversationTitleReplacementReported,
)
from core_runtime.ui_model_state_native_v4 import (
    NativeUiModelStateFailure,
    NativeUiModelStatePublicationUnconfirmed,
    NativeUiModelStateRequest,
)
from core_runtime.ui_preferences_native_v4 import (
    NativeUiPreferencesFailure,
    NativeUiPreferencesPublicationUnconfirmed,
    NativeUiPreferencesRequest,
    NativeUiPreferencesUnsupported,
)
from core_runtime.ui_settings_view_native_v4 import (
    MAX_INPUT_BYTES as _UI_SETTINGS_VIEW_INPUT_LIMIT,
    MAX_OUTPUT_BYTES as _UI_SETTINGS_VIEW_RESULT_LIMIT,
    ROLES as _UI_SETTINGS_VIEW_ROLES,
    NativeUiSettingsViewFailure,
    NativeUiSettingsViewRequest,
    NativeUiSettingsViewTransport,
    NativeUiSettingsViewUnsupported,
)
from tobkiri_host.models import RequestContext
from tobkiri_protocol.canonical import (
    MAX_CANONICAL_JSON_BYTES,
    MAX_SAFE_INTEGER,
    canonical_digest,
    canonical_json,
    strict_loads,
)
from tobkiri_protocol.saved_conversation import validate_saved_conversation_input

_SOCKET_ENV = "TOBKIRI_NATIVE_PROVIDER_PREPARE_SOCKET"
_OWNER_ENV = "TOBKIRI_NATIVE_PROVIDER_PREPARE_OWNER"
_MODEL_ACCESS_EFFECT_VALIDATION_ENV = "TOBKIRI_NATIVE_MODEL_ACCESS_EFFECT_VALIDATION"
_MODEL_ACCESS_EFFECT_VALIDATION_LIMIT = 2 * 1024 * 1024 + 64
_MODEL_ACCESS_EFFECT_VALIDATION_RESULT = b'{"valid":true}'
_MODEL_ACCESS_EFFECT_VALIDATION_FAILURES = frozenset({
    b"model-access-effect-invalid", b"model-access-effect-canonical",
    b"model-access-effect-input-limit",
})

_CONVERSATION_TITLE_ENV = "TOBKIRI_NATIVE_CONVERSATION_TITLE_UPDATE"
_CONVERSATION_TITLE_LIMIT = 1024 * 1024
_CONVERSATION_TITLE_PRECLOCK = b"conversation-title-preclock-owner-required"
_CONVERSATION_TITLE_REPLACEMENT_REPORTED = (
    b"conversation-title-replacement-reported-error"
)
_CONVERSATION_TITLE_SOURCE_FAILURES = frozenset(
    b"conversation-title-source-" + suffix
    for suffix in (b"value-error", b"not-found", b"conflict", b"failure")
)

_PROVIDER_REMOTE_PUBLICATION_ENV = "TOBKIRI_NATIVE_PROVIDER_REMOTE_PUBLICATION"
_PROVIDER_REMOTE_PUBLICATION_LIMIT = 1024 * 1024
_PROVIDER_REMOTE_PUBLICATION_RESULT = b'{"saved":true}'
_PROVIDER_REMOTE_PUBLICATION_SOURCE_FAILURES = frozenset(
    b"provider-remote-publication-" + suffix for suffix in (
        b"source-value-error", b"source-conflict", b"source-failure", b"requires-owner",
        b"limit", b"resource", b"clock",
    )
)
_PROVIDER_REMOTE_PUBLICATION_PRECLOCK = (
    b"provider-remote-publication-preclock-owner-required"
)

_PROVIDER_MODEL_ACCESS_PUBLICATION_ENV = (
    "TOBKIRI_NATIVE_PROVIDER_MODEL_ACCESS_PUBLICATION"
)
_PROVIDER_MODEL_ACCESS_PUBLICATION_LIMIT = 1024 * 1024
_PROVIDER_MODEL_ACCESS_PUBLICATION_PRECLOCK = (
    b"provider-model-access-publication-preclock-owner-required"
)
_PROVIDER_MODEL_ACCESS_REPLACEMENT_REPORTED = (
    b"provider-model-access-publication-replacement-reported-error"
)
_PROVIDER_MODEL_ACCESS_PUBLICATION_FAILURES = frozenset(
    b"provider-model-access-publication-" + suffix
    for suffix in (
        b"source-value-error", b"source-conflict", b"source-key-error",
        b"source-failure", b"requires-owner", b"limit", b"resource", b"clock",
    )
)

_PROVIDER_PUBLIC_PREPARE_ENV = "TOBKIRI_NATIVE_PROVIDER_PUBLIC_PREPARE"
_LINKED_CONVERSATION_READ_ENV = "TOBKIRI_NATIVE_LINKED_CONVERSATION_READ"
_APPEND_ENV = "TOBKIRI_NATIVE_CONVERSATION_APPEND"
_SIDE_CHAT_APPEND_ENV = "TOBKIRI_NATIVE_CONVERSATION_SIDE_CHAT_APPEND"
_SAVED_TURN_READ_ENV = "TOBKIRI_NATIVE_SAVED_TURN_READ"
_SAVED_TURN_START_ENV = "TOBKIRI_NATIVE_SAVED_TURN_START"
_TURN_CANCELLATION_ENV = "TOBKIRI_NATIVE_SAVED_TURN_CANCELLATION"
_GUIDANCE_STOP_ENV = "TOBKIRI_NATIVE_GUIDANCE_STOP"
_SAVED_INPUT_ENV = "TOBKIRI_NATIVE_SAVED_INPUT"
_CALENDAR_SAVED_INPUT_ENV = "TOBKIRI_NATIVE_CALENDAR_SAVED_INPUT"
_CALENDAR_MANUAL_SAVED_INPUT_ENV = "TOBKIRI_NATIVE_CALENDAR_MANUAL_SAVED_INPUT"
_CALENDAR_STATUS_SAVED_INPUT_ENV = "TOBKIRI_NATIVE_CALENDAR_STATUS_SAVED_INPUT"
_SIDE_CHAT_START_ENV = "TOBKIRI_NATIVE_SIDE_CHAT_SAVED_TURN_START"
_CALENDAR_START_ENV = "TOBKIRI_NATIVE_CALENDAR_SAVED_TURN_START"
_CALENDAR_MANUAL_START_ENV = "TOBKIRI_NATIVE_CALENDAR_MANUAL_SAVED_TURN_START"
_CALENDAR_STATUS_START_ENV = "TOBKIRI_NATIVE_CALENDAR_STATUS_SAVED_TURN_START"
_SAVED_ORCHESTRATION_ENV = "TOBKIRI_NATIVE_SAVED_ORCHESTRATION"
_CALENDAR_SAVED_ORCHESTRATION_ENV = (
    "TOBKIRI_NATIVE_CALENDAR_SAVED_ORCHESTRATION_MANIFEST"
)
_CALENDAR_MANUAL_SAVED_ORCHESTRATION_ENV = (
    "TOBKIRI_NATIVE_CALENDAR_MANUAL_SAVED_ORCHESTRATION_MANIFEST"
)
_CALENDAR_STATUS_SAVED_ORCHESTRATION_ENV = (
    "TOBKIRI_NATIVE_CALENDAR_STATUS_SAVED_ORCHESTRATION_MANIFEST"
)
_CALENDAR_ORCHESTRATION_MARKERS = {
    "calendar": _CALENDAR_SAVED_ORCHESTRATION_ENV,
    "calendar-manual": _CALENDAR_MANUAL_SAVED_ORCHESTRATION_ENV,
    "calendar-status": _CALENDAR_STATUS_SAVED_ORCHESTRATION_ENV,
}
_APPLICATION_PRESENTATION_ENV = "TOBKIRI_NATIVE_APPLICATION_PRESENTATION"
_CONVERSATION_COMPLETE_ENV = "TOBKIRI_NATIVE_CONVERSATION_COMPLETE"
_WORKFLOW_MESSAGES_ENV = "TOBKIRI_NATIVE_WORKFLOW_MESSAGES"
_SHELL_POLICY_ENV = "TOBKIRI_NATIVE_SHELL_POLICY"
_MCP_GATEWAY_ENV = "TOBKIRI_NATIVE_MCP_GATEWAY"
_MEDIA_INSPECT_ENV = "TOBKIRI_NATIVE_MEDIA_INSPECT"
_MEDIA_FILE_READ_ENV = "TOBKIRI_NATIVE_MEDIA_FILE_READ"
_MEDIA_FILE_STAT_ENV = "TOBKIRI_NATIVE_MEDIA_FILE_STAT"
_FILE_LIST_ENV = "TOBKIRI_NATIVE_FILE_LIST_ARTIFACT"
_FILE_SEARCH_ENV = "TOBKIRI_NATIVE_FILE_SEARCH_ARTIFACT"
_SCHEDULED_SOURCE_LEDGER_ENV = "TOBKIRI_NATIVE_SCHEDULED_SOURCE_LEDGER"
_JOB_DISPATCH_STATUS_ENV = "TOBKIRI_NATIVE_JOB_DISPATCH_STATUS"
_SAVED_CALCULATOR_ENV = "TOBKIRI_NATIVE_SAVED_CALCULATOR"
_SAVED_CALCULATOR_WASM_ENV = "TOBKIRI_NATIVE_SAVED_CALCULATOR_WASM_MANIFEST"
_SIDE_CHAT_CALCULATOR_ENV = "TOBKIRI_NATIVE_SIDE_CHAT_CALCULATOR"
_CALENDAR_CALCULATOR_ENV = "TOBKIRI_NATIVE_CALENDAR_CALCULATOR"
_CALENDAR_MANUAL_CALCULATOR_ENV = "TOBKIRI_NATIVE_CALENDAR_MANUAL_CALCULATOR"
_CALENDAR_STATUS_CALCULATOR_ENV = "TOBKIRI_NATIVE_CALENDAR_STATUS_CALCULATOR"
_INCOMING_ORDINARY_CALCULATOR_ENV = "TOBKIRI_NATIVE_INCOMING_ORDINARY_CALCULATOR"
_INCOMING_CALENDAR_CALCULATOR_ENV = "TOBKIRI_NATIVE_INCOMING_CALENDAR_CALCULATOR"
_INCOMING_CALENDAR_MANUAL_CALCULATOR_ENV = (
    "TOBKIRI_NATIVE_INCOMING_CALENDAR_MANUAL_CALCULATOR"
)
_CALENDAR_CALCULATOR_ROLE_MARKERS = {
    "calendar": _CALENDAR_CALCULATOR_ENV,
    "calendar-manual": _CALENDAR_MANUAL_CALCULATOR_ENV,
    "calendar-status": _CALENDAR_STATUS_CALCULATOR_ENV,
}
_INCOMING_CALENDAR_CALCULATOR_ROLE_MARKERS = {
    "calendar": _INCOMING_CALENDAR_CALCULATOR_ENV,
    "calendar-manual": _INCOMING_CALENDAR_MANUAL_CALCULATOR_ENV,
}
_SCHEDULED_SOURCE_LEDGER_ROLE_MARKERS = {
    "calendar": _CALENDAR_START_ENV,
    "calendar-manual": _CALENDAR_MANUAL_START_ENV,
    "calendar-status": _CALENDAR_STATUS_START_ENV,
}
_SAVED_LOCAL_CHAT_ENV = "TOBKIRI_NATIVE_SAVED_LOCAL_CHAT"
_PROVIDER_SNAPSHOT_ENV = "TOBKIRI_NATIVE_PROVIDER_SNAPSHOT"
_UI_MODEL_STATE_ENV = "TOBKIRI_NATIVE_UI_MODEL_STATE"
_UI_PREFERENCES_ENV = "TOBKIRI_NATIVE_UI_PREFERENCES"
_UI_SETTINGS_VIEW_ENV = "TOBKIRI_NATIVE_UI_SETTINGS_VIEW"
_UI_MODEL_STATE_RECOVERY_REJECTIONS = frozenset({
    b"recovered-conflict", b"recovered-invalid",
})
_AI_ROUTING_ENV = "TOBKIRI_NATIVE_AI_ROUTING"
_AI_STREAM_RESULT_ENV = "TOBKIRI_NATIVE_AI_STREAM_RESULT"
_AI_USAGE_COST_ENV = "TOBKIRI_NATIVE_AI_USAGE_COST"
_AI_TOOL_INTENTS_ENV = "TOBKIRI_NATIVE_AI_TOOL_INTENTS"
_AI_PIPELINE_ENV = "TOBKIRI_NATIVE_AI_PIPELINE"
_AI_GATEWAY_RESULT_ENV = "TOBKIRI_NATIVE_AI_GATEWAY_RESULT"
_AI_GATEWAY_QUOTE_RESULT_ENV = "TOBKIRI_NATIVE_AI_GATEWAY_QUOTE_RESULT"
_AI_GATEWAY_REVIEWER_QUOTE_RESULT_ENV = (
    "TOBKIRI_NATIVE_AI_GATEWAY_REVIEWER_QUOTE_RESULT"
)
_AI_GATEWAY_REVIEWER_GENERATE_RESULT_ENV = (
    "TOBKIRI_NATIVE_AI_GATEWAY_REVIEWER_GENERATE_RESULT"
)
_AI_GATEWAY_POLICY_ENV = "TOBKIRI_NATIVE_AI_GATEWAY_POLICY"
_OWNER = re.compile(r"([0-9]{1,10}):([0-9]{1,20}):([0-9]{1,6})")
_INSTANCE = re.compile(r"[0-9a-f]{32}")
_MODEL_RESOLVE_IDENTIFIER = re.compile(r"[A-Za-z0-9][A-Za-z0-9._:/-]{0,255}")
_TURN_IDENTIFIER = re.compile(r"[A-Za-z0-9][A-Za-z0-9._:-]{0,255}")
_TURN_INPUT_DIGEST = re.compile(r"sha256:[0-9a-f]{64}")
_CALENDAR_SOURCE_KEY = re.compile(r"[A-Za-z0-9][A-Za-z0-9._:/-]{0,255}")
_SAVED_INPUT_PROJECTED_FIELDS = ("task_context", "resolved_chat_references")
_TURN_REFERENCE_LIMIT = 2 * 1024
_SAVED_TURN_REQUEST_ID = re.compile(r"saved-turn\.[0-9a-f]{64}")
_SAVED_MESSAGE_ID = re.compile(r"message:[0-9a-f]{64}")
_WORKSPACE_ID = re.compile(r"[A-Za-z0-9][A-Za-z0-9._:-]{0,127}")
_WORKSPACE_IDENTITY = re.compile(r"[0-9a-f]{64}")
_WORKSPACE_ROOT_BYTES = 4096
_SOL_LOCAL = 0
_LOCAL_PEERPID = 2
_SOCKET_PATH_MAX = 103  # Darwin sockaddr_un.sun_path includes the terminating NUL.
_FRAME = struct.Struct("!BI")
_START, _CHECK, _LIVE = 1, 2, 3
_PLAN, _FAILURE, _CANCEL = 7, 8, 9
_INAPPLICABLE = 10
_PUBLISH_CHECK, _PUBLISH_PERMIT = 11, 12
_START_APPEND = 13
_BODY_READY, _ORCHESTRATION_INPUT = 14, 15
_SAVED_LOCAL_CHAT_INPUT, _DISPATCH_CHECK, _DISPATCH_PERMIT = 16, 17, 18
_PROJECTED_LOCAL_CHAT = 19
_START_UI_PREFERENCES = 20
_JSON_LIMIT = 16 * 1024
_UI_PREFERENCES_REQUEST_LIMIT = 64 * 1024
_UI_PREFERENCES_START_LIMIT = 80 * 1024
_UI_PREFERENCES_RESULT_LIMIT = 64 * 1024 + 64
_APPEND_START_LIMIT = 1024 * 1024
_OWNER_RESULT_LIMIT = 1024 * 1024
# Model Access replies also carry the fresh Registry and a quoted owner result.
_MODEL_ACCESS_CATALOG_PAGE_BYTES = _OWNER_RESULT_LIMIT // 2
_TURN_START_RESULT_LIMIT = _OWNER_RESULT_LIMIT + 128
# The Host borrows the same bridge allowance as the Registry owner routes.
# The managed Launcher's Wasm instance has its own physical memory cap.
CONVERSATION_GET_MINIMUM_MEMORY = MINIMUM_PREPARE_MEMORY
CONVERSATION_APPEND_MINIMUM_MEMORY = MINIMUM_PREPARE_MEMORY
CONVERSATION_CONFIRMATION_MINIMUM_MEMORY = MINIMUM_PREPARE_MEMORY
MODEL_RESOLVE_MINIMUM_MEMORY = MINIMUM_PREPARE_MEMORY
AI_ROUTING_MINIMUM_MEMORY = MINIMUM_PREPARE_MEMORY
SAVED_RECEIPT_MINIMUM_MEMORY = MINIMUM_PREPARE_MEMORY
SAVED_TURN_READ_MINIMUM_MEMORY = MINIMUM_PREPARE_MEMORY
SAVED_TURN_START_MINIMUM_MEMORY = MINIMUM_PREPARE_MEMORY
SAVED_INPUT_MINIMUM_MEMORY = MINIMUM_PREPARE_MEMORY
SAVED_TURN_SETTLEMENT_MINIMUM_MEMORY = MINIMUM_PREPARE_MEMORY
SAVED_ORCHESTRATION_MINIMUM_MEMORY = MINIMUM_PREPARE_MEMORY
APPLICATION_PRESENTATION_MINIMUM_MEMORY = MINIMUM_PREPARE_MEMORY
_APPLICATION_PRESENTATION_INPUT_LIMIT = 128 * 1024
CONVERSATION_COMPLETE_MINIMUM_MEMORY = MINIMUM_PREPARE_MEMORY
_CONVERSATION_COMPLETE_INPUT_LIMITS = {"prepare": 1024 * 1024, "finish": 512 * 1024}
WORKFLOW_MESSAGES_MINIMUM_MEMORY = MINIMUM_PREPARE_MEMORY
SAVED_CALCULATOR_MINIMUM_MEMORY = MINIMUM_PREPARE_MEMORY
_CALCULATOR_EXPRESSION_LIMIT = 2048
_CALCULATOR_VALIDATION_ERROR = re.compile(r"[A-Za-z ]{1,128}")
_CALCULATOR_VALIDATION_REPLY_LIMIT = 140
_WORKFLOW_MESSAGES_LIMIT = 512 * 1024
SHELL_POLICY_MINIMUM_MEMORY = MINIMUM_PREPARE_MEMORY
_SHELL_POLICY_LIMIT = 1024 * 1024
MCP_GATEWAY_MINIMUM_MEMORY = MINIMUM_PREPARE_MEMORY
_MCP_GATEWAY_INPUT_LIMITS = {"prepare-call": 64 * 1024, "project-result": 512 * 1024}
_MCP_GATEWAY_REPLY_LIMIT = 512 * 1024
MEDIA_INSPECT_MINIMUM_MEMORY = MINIMUM_PREPARE_MEMORY
_MEDIA_INSPECT_REPLY_LIMIT = 6 * 4 * 1024 * 1024 + 64 * 1024
_MEDIA_INSPECT_INPUT_LIMITS = {
    "prepare-inspection": 64 * 1024,
    "project-result": _MEDIA_INSPECT_REPLY_LIMIT,
}
_MEDIA_FILE_READ_PHASE = "read-document-file"
_MEDIA_FILE_STAT_PHASE = "stat-media-file"
_MEDIA_FILE_PATH_LIMIT = 4_096
_MEDIA_FILE_READ_LIMIT = 4 * 1024 * 1024
_MEDIA_FILE_SIZE_BYTES = 8
_MEDIA_FILE_STAT_BYTES = 25
_FILE_LIST_DIRECTORY_CHARACTERS = 4_096
_FILE_LIST_DIRECTORY_BYTES = 16_384
_FILE_LIST_RESULT_LIMIT = 10 * 1024 * 1024
_FILE_SEARCH_DIRECTORY_CHARACTERS = 4_096
_FILE_SEARCH_DIRECTORY_BYTES = 16_384
_FILE_SEARCH_PATTERN_CHARACTERS = 4_096
_FILE_SEARCH_PATTERN_BYTES = 16_384
_FILE_SEARCH_INPUT_LIMIT = 32_772
_FILE_SEARCH_RESULT_LIMIT = 10 * 1024 * 1024
_FILE_SEARCH_ITEM_LIMIT = 10_000
_FILE_SEARCH_PATH_LENGTH_BYTES = 4
_FILE_READ_ENV = "TOBKIRI_NATIVE_FILE_READ_ARTIFACT"
_FILE_READ_PATH_CHARACTERS = 4_096
_FILE_READ_PATH_BYTES = 16_384
_FILE_READ_LIMIT = 4 * 1024 * 1024
_FILE_READ_RESULT_LIMIT = _FILE_READ_LIMIT + 9
_FILE_LIST_ITEM_LIMIT = 10_000
_FILE_LIST_PATH_LENGTH_BYTES = 4
_FILE_LIST_ENTRY_TRAILER_BYTES = 9
_FILE_LIST_READ_CHUNK_BYTES = 64 * 1024
_SAVED_MESSAGES_LIMIT = 512 * 1024
_SCHEDULED_SOURCE_LEDGER_INPUT_LIMIT = 256 * 1024
_SCHEDULED_SOURCE_LEDGER_REPLY_LIMIT = 128 * 1024 + 128
_JOB_DISPATCH_STATUS_INPUT_LIMIT = 448 * 1024
_JOB_DISPATCH_STATUS_REPLY_LIMIT = 352 * 1024
_JOB_DISPATCH_STATUS_ROW_LIMIT = 256 * 1024
_JOB_DISPATCH_STATUS_RESULT_LIMIT = 64 * 1024
_SAVED_CALCULATOR_INPUT_LIMIT = 448 * 1024
_SAVED_CALCULATOR_REPLY_LIMIT = _JSON_LIMIT
_JOB_DISPATCH_STATUSES = frozenset({
    "accepted", "running", "waiting", "waiting_approval",
    "reconciliation_required", "cancellation_pending", "unknown", "unavailable",
    "ok", "completed", "failed", "cancelled",
})
SAVED_LOCAL_CHAT_MINIMUM_MEMORY = MINIMUM_PREPARE_MEMORY
PROVIDER_SNAPSHOT_MINIMUM_MEMORY = MINIMUM_PREPARE_MEMORY
SAVED_LOCAL_CHAT_MAX_INPUT_BYTES = 1024 * 1024
SAVED_LOCAL_CHAT_MAX_RESULT_BYTES = 4 * 1024 * 1024
_AI_ROUTING_LIMIT = 1024 * 1024
AI_USAGE_COST_INPUT_FIELDS = frozenset({
    "usage", "pricing", "usage_provenance", "pricing_revision",
})
AI_TOOL_INTENTS_INPUT_FIELDS = frozenset({"request_id", "intents"})
_AI_GATEWAY_RESULT_INPUT_FIELDS = frozenset({
    "role", "value", "request_id", "candidate",
})
_AI_GATEWAY_STREAM_RESULT_FIELDS = frozenset({"tool_intents", "events", "attempts"})
_AI_GATEWAY_POLICY_INPUT_FIELDS = {
    "model-profile": frozenset({
        "phase", "identifier", "resolved_profile_id", "model_id",
        "profile_requirements", "request_requirements",
        "profile_parameters", "request_parameters",
    }),
    "route-requirement": frozenset({"phase", "requirements"}),
}
_AI_GATEWAY_REQUIREMENT_LIST_FIELDS = frozenset({"modalities", "capabilities"})
_AI_GATEWAY_REQUIREMENT_BOOL_FIELDS = frozenset({"tool_calling", "thinking"})
_AI_GATEWAY_REQUIREMENT_OPTIONAL_STR_FIELDS = frozenset({
    "data_residency", "preferred_model_id", "preferred_provider_id",
    "preferred_provider_instance_id",
})
_AI_GATEWAY_REQUIREMENT_RESULT_FIELDS = (
    _AI_GATEWAY_REQUIREMENT_LIST_FIELDS | _AI_GATEWAY_REQUIREMENT_BOOL_FIELDS
    | _AI_GATEWAY_REQUIREMENT_OPTIONAL_STR_FIELDS
    | {"minimum_context", "request_surface", "maximum_cost", "health_max_age"}
)
_AI_GATEWAY_CANDIDATE_FIELDS = frozenset({
    "model_id", "provider_instance_id", "catalog_provider_instance_id",
    "catalog_revision",
})
_AI_GATEWAY_QUOTE_ROLES = frozenset({"quote-generate", "quote-stream"})
_AI_GATEWAY_QUOTE_IDENTITY_FIELDS = _AI_GATEWAY_CANDIDATE_FIELDS | {"pricing_revision"}
_AI_GATEWAY_QUOTE_PRICING_FIELDS = frozenset({"input", "output", "currency"})
AI_PIPELINE_PREPARE_REQUIRED_FIELDS = frozenset({"request_id", "decision_time"})
AI_PIPELINE_FAILOVER_INPUT_FIELDS = frozenset({
    "allow_failover", "idempotency_key", "tools", "error_code", "attempt",
    "candidate_count", "deadline", "decision_time",
})
_AI_PIPELINE_PREPARE_RESULT_FIELDS = frozenset({
    "request_id", "decision_time", "deadline", "messages", "input",
    "parameters", "tools", "requirements", "credential_handle", "idempotency_key",
    "allow_failover", "policy_revision", "conversation_id", "profile_id",
    "model_profile_id", "model_reference",
})
_AI_PIPELINE_FAILOVER_CHECKS = (
    "explicitly_allowed", "idempotency_bound", "tool_free", "retryable_error",
    "candidate_available", "deadline_remaining",
)
# Reserve START identity space even if each ID character needs a JSON escape.
CONVERSATION_GET_MAX_ID_CHARS = _JSON_LIMIT // 8
SAVED_RECEIPT_MAX_ID_CHARS = _JSON_LIMIT // 8
SAVED_TURN_READ_MAX_ID_CHARS = 256
SAVED_TURN_CANCELLATION_MINIMUM_MEMORY = MINIMUM_PREPARE_MEMORY
_MODEL_SAVE_MAX_NODES = 100_000
_OWNER_MAX_INTEGER_DIGITS = 4300
_FAILURES = frozenset({
    b"denied", b"approval-required", b"cancelled", b"not-found", b"invalid",
    b"limit-exceeded", b"conflict", b"unavailable", b"internal",
})
_PROVIDER_PUBLIC_PREPARE_SOURCE_FAILURES = frozenset(
    code.encode("ascii") for code in PUBLIC_PREPARE_SOURCE_ERRORS
)
_SAVED_CALCULATOR_GRANT_ID = re.compile(
    r"policy-derived-v1-[0-9a-f]{64}-[0-9a-f]{64}"
)
_CONVERSATION_COMPLETE_FAILURES = frozenset({
    b"invalid", b"limit-exceeded", b"cancelled", b"denied", b"unavailable",
})
_MCP_GATEWAY_FAILURES = frozenset({
    b"invalid", b"limit-exceeded", b"cancelled", b"denied", b"unavailable",
})
_MEDIA_INSPECT_FAILURES = frozenset({
    b"invalid", b"limit-exceeded", b"cancelled", b"denied", b"unavailable",
})
_LEGACY_READ_FAILURE = b"legacy-read-required"
_CONVERSATION_LEGACY_READ_FAILURE = b"requires-legacy-read"
_TURN_CANCELLATION_LEGACY_FAILURE = _LEGACY_READ_FAILURE
_LEGACY_REQUEST_FAILURE = b"legacy-request"
_JOB_DISPATCH_STATUS_LEGACY_CODEC = b"requires-legacy-codec"
_LOCAL_CHAT_POLICY_FAILURES = frozenset({
    b"policy-model-denied", b"policy-model-invalid", b"policy-parameters-invalid",
})
_PUBLICATION_UNCONFIRMED = b"publication-unconfirmed"
_SAVED_CALCULATOR_FAILURES = frozenset({
    b"denied", b"cancelled", b"invalid", b"limit-exceeded", b"unavailable",
    _PUBLICATION_UNCONFIRMED,
})
_INBOUND_LIMITS = {
    _CHECK: 0,
    _INAPPLICABLE: 0,
}
_POLL_SECONDS = 0.05
_CLEANUP_SECONDS = 10.0
_NANOS_PER_SECOND = 1_000_000_000
_U64_MAX = (1 << 64) - 1
_CONNECTION_ERROR = "native Provider preparation connection failed"


class NativeProviderPrepareUnavailable(RuntimeError):
    """The authenticated Launcher declined this request before any native work."""


class NativeProviderPublicPrepareFailure(RuntimeError):
    """A funded public preparation failed without granting publication authority."""

    def __init__(self, code: str) -> None:
        super().__init__(f"native public Provider preparation failed ({code})")
        self.code = code


class NativeModelSaveFailure(RuntimeError):
    """The Launcher reported a model save failure before publication permission."""

    def __init__(self, code: str) -> None:
        super().__init__(f"native Model Settings save failed ({code})")
        self.code = code


class NativeConversationGetFailure(RuntimeError):
    """The Launcher returned a typed failure from the conversation owner."""

    def __init__(self, code: str) -> None:
        super().__init__(f"native Conversation GET failed ({code})")
        self.code = code


class NativeConversationCompleteFailure(RuntimeError):
    """An authenticated guest or Launcher rejection of one Conversation phase."""

    def __init__(self, phase: ConversationCompletePhase, code: str) -> None:
        super().__init__(f"native Conversation {phase} failed ({code})")
        self.code = code


class NativeMcpGatewayFailure(RuntimeError):
    """An authenticated rejection of one pure MCP Gateway phase."""

    def __init__(self, phase: McpGatewayPhase, code: str) -> None:
        super().__init__(f"native MCP Gateway {phase} failed ({code})")
        self.phase = phase
        self.code = code


class NativeMediaInspectFailure(RuntimeError):
    """An authenticated rejection of one read-only Media Inspect phase."""

    def __init__(self, phase: MediaInspectPhase | _MediaFilePhase, code: str) -> None:
        super().__init__(f"native Media Inspect {phase} failed ({code})")
        self.phase = phase
        self.code = code


class NativeConversationAppendFailure(RuntimeError):
    """The Launcher returned a typed append failure before publication permission."""

    def __init__(self, code: str) -> None:
        super().__init__(f"native Conversation append failed ({code})")
        self.code = code


class NativeConversationAppendPublicationUnconfirmed(RuntimeError):
    """A permitted append has no confirmed Conversation owner result."""


class NativeModelResolveFailure(RuntimeError):
    """The Launcher returned a typed failure from the Model Registry owner."""

    def __init__(self, code: str) -> None:
        super().__init__(f"native Model Resolve failed ({code})")
        self.code = code


class NativeAiRoutingFailure(RuntimeError):
    """A typed routing failure that does not permit compatibility fallback."""

    def __init__(self, code: str) -> None:
        super().__init__(f"native AI routing failed ({code})")
        self.code = code


class NativeSavedReceiptFailure(RuntimeError):
    """The Launcher returned a typed failure from the saved receipt owner."""

    def __init__(self, code: str) -> None:
        super().__init__(f"native Saved Receipt lookup failed ({code})")
        self.code = code


class NativeSavedTurnReadFailure(RuntimeError):
    """The Launcher returned a typed failure from the saved Turn owner."""

    def __init__(self, code: str) -> None:
        super().__init__(f"native saved Turn read failed ({code})")
        self.code = code


class NativeSavedTurnStartFailure(RuntimeError):
    """The Launcher returned a typed saved Turn failure before any permit."""

    def __init__(self, code: str) -> None:
        super().__init__(f"native saved Turn start failed ({code})")
        self.code = code


class NativeSavedTurnCancellationFailure(RuntimeError):
    """The Launcher rejected a stop before it could publish an owner change."""

    def __init__(self, code: str) -> None:
        super().__init__(f"native saved-turn cancellation failed ({code})")
        self.code = code


class NativeSavedTurnCancellationPublicationUnconfirmed(RuntimeError):
    """A permitted stop has no confirmed Turn owner result."""


class NativeSavedInputFailure(RuntimeError):
    """The Launcher rejected a Saved Turn input before publication permission."""

    def __init__(self, code: str) -> None:
        super().__init__(f"native Saved Turn input failed ({code})")
        self.code = code


class NativeSavedOrchestrationFailure(RuntimeError):
    """The Launcher returned a typed failure for a pure orchestration step."""

    def __init__(self, code: str) -> None:
        super().__init__(f"native Saved Orchestration step failed ({code})")
        self.code = code


class NativeJobDispatchStatusLegacyCodec(RuntimeError):
    """The original dispatch row requires its legacy codec before publication."""


class NativeSavedLocalChatFailure(RuntimeError):
    """A typed saved local chat failure that does not permit fallback."""

    def __init__(self, code: str) -> None:
        super().__init__(f"native saved local chat failed ({code})")
        self.code = code


class NativeSavedLocalChatDispatchUnconfirmed(RuntimeError):
    """The Launcher could have dispatched a POST without confirmed cleanup."""


class NativeModelSavePublicationUnconfirmed(RuntimeError):
    """A permitted Model Registry publication has no confirmed owner result."""


class NativeSavedTurnSettlementFailure(RuntimeError):
    """The Launcher reported a saved-turn settlement failure before its permit."""

    def __init__(self, code: str) -> None:
        super().__init__(f"native saved-turn settlement failed ({code})")
        self.code = code


class NativeSavedTurnSettlementPublicationUnconfirmed(RuntimeError):
    """A permitted settlement has no confirmed Turn owner result."""


class NativeSavedCalculatorFailure(RuntimeError):
    """The Launcher rejected Full Calculator settlement before its permit."""

    def __init__(self, code: str) -> None:
        super().__init__(f"native saved Calculator settlement failed ({code})")
        self.code = code


class NativeSavedCalculatorPublicationUnconfirmed(RuntimeError):
    """A permitted Calculator settlement has no confirmed Authority result."""


class NativeConversationConfirmationFailure(RuntimeError):
    """The Launcher reported a Conversation failure before publication permission."""

    def __init__(self, code: str) -> None:
        super().__init__(f"native Conversation confirmation failed ({code})")
        self.code = code


class NativeConversationConfirmationPublicationUnconfirmed(RuntimeError):
    """A permitted confirmation has no confirmed Conversation owner result."""


class _ProtocolError(RuntimeError):
    """A fixed transport or protocol failure without peer-supplied details."""


class NativeConversationTitleFailure(RuntimeError):
    """A closed original-owner rejection before title publication permission."""

    def __init__(self, code: str) -> None:
        super().__init__("native Conversation title update was rejected")
        self.code = code


class NativeConversationTitleUnsupported(RuntimeError):
    """The drained native operation requires the original owner before Wasm."""


class NativeConversationTitleUnconfirmed(RuntimeError):
    """A permitted title update has no confirmed original owner result."""


@dataclass(frozen=True)
class NativeConversationTitleRequest:
    """Borrow the exact signed title mutation and its live publication fence."""

    context: RequestContext
    runtime_instance: str
    deadline_monotonic: float
    assert_current: Callable[[], None]
    request: Mapping[str, Any]
    mark_publication_possible: Callable[[], None]


class NativeProviderRemotePublicationFailure(RuntimeError):
    """Closed source failure before the remote Registry publication permit."""

    def __init__(self, code: str) -> None:
        super().__init__("native Provider Registry publication was rejected")
        self.code = code


class NativeProviderRemotePublicationUnsupported(RuntimeError):
    """The joined native operation proved unsupported before publication."""


class NativeProviderRemotePublicationUnconfirmed(RuntimeError):
    """A permitted remote Registry publication has no confirmed owner result."""


@dataclass(frozen=True)
class NativeProviderRemotePublicationRequest:
    """Borrow only checked public post-ACK values from one approved execution."""

    context: RequestContext
    runtime_instance: str
    deadline_monotonic: float
    assert_current: Callable[[], None]
    prepared_record: Mapping[str, Any]
    credential_handle: str
    expected_revision: Any
    mark_publication_possible: Callable[[], None]


class NativeProviderModelAccessPublicationFailure(RuntimeError):
    """A closed Model Access owner rejection before publication permission."""

    def __init__(self, code: str) -> None:
        super().__init__("native Model Access publication was rejected")
        self.code = code


class NativeProviderModelAccessPublicationUnsupported(RuntimeError):
    """The bounded Model Access operation needs its owner before clock."""


class NativeProviderModelAccessPublicationUnconfirmed(RuntimeError):
    """A permitted Model Access replacement has no confirmed owner result."""


class NativeProviderModelAccessReplacementReported(OSError):
    """The joined original Model Access replacement reported its own failure."""

    def __init__(self) -> None:
        super().__init__("Provider Registry replacement reported an error")


@dataclass(frozen=True)
class NativeProviderModelAccessPublicationRequest:
    """Borrow the approved policy CAS with the original execute's live fence."""

    context: RequestContext
    runtime_instance: str
    deadline_monotonic: float
    assert_current: Callable[[], None]
    provider_instance_id: str
    policy: Mapping[str, Any]
    expected_revision: int
    mark_publication_possible: Callable[[], None]


class NativeModelAccessEffectValidationFailure(ValueError):
    """A closed rejection from the signed pure Model Access validator."""

    def __init__(self, code: str) -> None:
        super().__init__("model access effect plan is invalid")
        self.code = code


@dataclass(frozen=True)
class NativeModelAccessEffectValidationRequest:
    """Borrow one live coordinator inspection; preserve its original JSON DATA."""

    context: RequestContext
    runtime_instance: str
    deadline_monotonic: float
    assert_current: Callable[[], None]
    request: Mapping[str, Any]
    plan: Mapping[str, Any]


@dataclass(frozen=True)
class NativeModelSettingsRequest:
    """Borrow the original settings request's capture and live guard."""

    context: RequestContext
    runtime_instance: str
    deadline_monotonic: float
    assert_current: Callable[[], None]


@dataclass(frozen=True)
class NativeModelSaveRequest:
    """Borrow the signed Settings request, Provider projection, and live guard."""

    context: RequestContext
    runtime_instance: str
    deadline_monotonic: float
    assert_current: Callable[[], None]
    request: Mapping[str, Any]
    provider: Mapping[str, Any]
    mark_publication_possible: Callable[[], None]


ConversationGetCaller = Literal["shell", "saved-turn", "saved-orchestration"]
LinkedConversationMode = Literal[
    "retain", "reuse", "retain-for-recheck", "recheck-child", "recheck-parent",
]


@dataclass(frozen=True)
class NativeConversationLinkedParent:
    """Select one Host-generated retention or reuse operation."""

    mode: LinkedConversationMode
    nonce: str


@dataclass(frozen=True)
class NativeConversationGetRequest:
    """Borrow the original Conversation GET capture and live guard."""

    context: RequestContext
    runtime_instance: str
    deadline_monotonic: float
    assert_current: Callable[[], None]
    caller: ConversationGetCaller
    conversation_id: str
    linked_parent: NativeConversationLinkedParent | None = None
    receive_presentation: (
        Callable[[Mapping[str, Any], Mapping[str, Any]], None] | None
    ) = None


@dataclass(frozen=True)
class NativeConversationListRequest:
    """Borrow the direct Shell conversation list capture and live guard."""

    context: RequestContext
    runtime_instance: str
    deadline_monotonic: float
    assert_current: Callable[[], None]
    receive_presentation: (
        Callable[[Mapping[str, Any], Mapping[str, Any]], None] | None
    ) = None


def is_native_linked_conversation_identifier(value: object) -> bool:
    """Check the strict owner identifier accepted on the linked GET path."""
    return isinstance(value, str) and _TURN_IDENTIFIER.fullmatch(value) is not None


ConversationAppendCaller = Literal["saved-turn", "side-chat"]


@dataclass(frozen=True)
class NativeConversationAppendRequest:
    """Borrow the signed Conversation append payload and its live guard."""

    context: RequestContext
    runtime_instance: str
    deadline_monotonic: float
    assert_current: Callable[[], None]
    request: Mapping[str, Any]
    mark_publication_possible: Callable[[], None]
    caller: ConversationAppendCaller = "saved-turn"


SavedReceiptCaller = Literal["saved-turn", "saved-reconcile"]
SavedTurnOrigin = Literal[
    "saved-turn", "saved-reconcile", "side-chat-turn", "side-chat-reconcile",
]
_SAVED_TURN_ORIGINS = ("saved-turn", "saved-reconcile", "side-chat-turn", "side-chat-reconcile")


@dataclass(frozen=True)
class NativeSavedReceiptRequest:
    """Borrow the original saved receipt lookup's capture and live guard."""

    context: RequestContext
    runtime_instance: str
    deadline_monotonic: float
    assert_current: Callable[[], None]
    caller: SavedTurnOrigin
    turn_id: str


@dataclass(frozen=True)
class NativeSavedTurnReadRequest:
    """Borrow the original saved Turn read's capture and live guard."""

    context: RequestContext
    runtime_instance: str
    deadline_monotonic: float
    assert_current: Callable[[], None]
    caller: SavedTurnOrigin
    turn_id: str


SavedTurnStartAction = Literal["begin", "claim"]
CalendarSavedCaller = Literal["calendar", "calendar-manual", "calendar-status"]
SavedTurnStartCaller = Literal["saved-turn", "side-chat"] | CalendarSavedCaller


@dataclass(frozen=True)
class NativeSavedTurnStartRequest:
    """Borrow the original saved Turn start binding and publication guard."""

    context: RequestContext
    runtime_instance: str
    deadline_monotonic: float
    assert_current: Callable[[], None]
    action: SavedTurnStartAction
    turn_id: str
    conversation_id: str
    conversation_revision: int
    input_digest: str
    source_digest: str
    mark_publication_possible: Callable[[], None]
    caller: SavedTurnStartCaller = "saved-turn"
    calendar_source_key: str | None = None


SavedTurnCancellationAction = Literal["request", "confirm"]


@dataclass(frozen=True)
class NativeSavedTurnCancellationRequest:
    """Borrow the stop invocation and its exact owner publication guard."""

    context: RequestContext
    runtime_instance: str
    deadline_monotonic: float
    assert_current: Callable[[], None]
    turn_id: str
    action: SavedTurnCancellationAction
    mark_publication_possible: Callable[[], None]


@dataclass(frozen=True)
class NativeGuidanceStopRequest:
    """Borrow the root stop binding and its exact owner publication guard."""

    context: RequestContext
    runtime_instance: str
    deadline_monotonic: float
    assert_current: Callable[[], None]
    turn_id: str
    expected_active_turn_id: str | None
    mark_publication_possible: Callable[[], None]


SavedInputCaller = Literal["saved-turn"] | CalendarSavedCaller


@dataclass(frozen=True)
class NativeSavedInputRequest:
    """Borrow the signed Turn Lifecycle invocation for input restoration or binding."""

    context: RequestContext
    runtime_instance: str
    deadline_monotonic: float
    assert_current: Callable[[], None]
    source: Mapping[str, Any]
    accepted: Mapping[str, Any] | None = None
    mark_publication_possible: Callable[[], None] | None = None
    caller: SavedInputCaller = "saved-turn"


SavedOrchestrationCaller = Literal["saved-turn"] | CalendarSavedCaller


@dataclass(frozen=True)
class NativeCalendarSourceBinding:
    """Identify the retained Calendar input owned by the current Profile."""

    key: str
    turn_id: str
    source_digest: str


@dataclass(frozen=True)
class NativeSavedOrchestrationRequest:
    """Borrow the signed Saved Orchestration invocation and step input."""

    context: RequestContext
    runtime_instance: str
    deadline_monotonic: float
    assert_current: Callable[[], None]
    input: Mapping[str, Any]
    caller: SavedOrchestrationCaller = "saved-turn"
    calendar_source: NativeCalendarSourceBinding | None = None


ApplicationPresentationRole = Literal["settings", "catalog", "commands"]


@dataclass(frozen=True)
class NativeApplicationPresentationRequest:
    """Borrow the live presentation operation selected by the Host."""

    context: RequestContext
    runtime_instance: str
    deadline_monotonic: float
    assert_current: Callable[[], None]
    role: ApplicationPresentationRole
    input: Mapping[str, Any]


ConversationCompletePhase = Literal["prepare", "finish"]


@dataclass(frozen=True)
class NativeConversationCompleteRequest:
    """Borrow the live Conversation invocation for one pure guest phase."""

    context: RequestContext
    runtime_instance: str
    deadline_monotonic: float
    assert_current: Callable[[], None]
    phase: ConversationCompletePhase
    input: Mapping[str, Any]


@dataclass(frozen=True)
class NativeWorkflowMessagesRequest:
    """Borrow the exact live Workflow child for read-only message assembly."""

    context: RequestContext
    runtime_instance: str
    deadline_monotonic: float
    assert_current: Callable[[], None]
    input: Mapping[str, Any]


@dataclass(frozen=True)
class NativeShellPolicyRequest:
    """Borrow the live Shell policy invocation for pure command classification."""

    context: RequestContext
    runtime_instance: str
    deadline_monotonic: float
    assert_current: Callable[[], None]
    input: Mapping[str, Any]


McpGatewayPhase = Literal["prepare-call", "project-result"]


@dataclass(frozen=True)
class NativeMcpGatewayRequest:
    """Borrow a live MCP Gateway invocation without granting effect dispatch."""

    context: RequestContext
    runtime_instance: str
    deadline_monotonic: float
    assert_current: Callable[[], None]
    phase: McpGatewayPhase
    input: Mapping[str, Any]


MediaInspectPhase = Literal["prepare-inspection", "project-result"]


@dataclass(frozen=True)
class NativeMediaInspectRequest:
    """Borrow the exact Media phase bytes and the verified Workspace binding."""

    context: RequestContext
    runtime_instance: str
    deadline_monotonic: float
    assert_current: Callable[[], None]
    phase: MediaInspectPhase
    input: bytes
    workspace: Mapping[str, Any]


_MediaFilePhase = Literal["read-document-file", "stat-media-file"]


@dataclass(frozen=True)
class _NativeMediaFileRequest:
    """Shared authenticated input for the exact Media File effects."""

    phase: ClassVar[_MediaFilePhase]
    context: RequestContext
    runtime_instance: str
    deadline_monotonic: float
    assert_current: Callable[[], None]
    relative_path: str
    workspace: Mapping[str, Any]


@dataclass(frozen=True)
class NativeMediaFileReadRequest(_NativeMediaFileRequest):
    """Borrow the live File and Workspace invocations for one raw document read."""

    phase = _MEDIA_FILE_READ_PHASE


@dataclass(frozen=True)
class NativeMediaFileStatRequest(_NativeMediaFileRequest):
    """Borrow the live File and Workspace invocations for one descriptor stat."""

    phase = _MEDIA_FILE_STAT_PHASE


@dataclass(frozen=True)
class NativeMediaFileStat:
    """Original file size, kind and signed nanosecond mtime from one descriptor."""

    kind: int
    size: int
    modified_ns: int


@dataclass(frozen=True)
class NativeFileListRequest:
    """Borrow a live original File list and its selected Workspace binding."""

    context: RequestContext
    runtime_instance: str
    deadline_monotonic: float
    assert_current: Callable[[], None]
    directory: str
    recursive: bool
    workspace: Mapping[str, Any]


@dataclass(frozen=True)
class NativeFileSearchRequest:
    """Borrow a live original File search and its selected Workspace binding."""

    context: RequestContext
    runtime_instance: str
    deadline_monotonic: float
    assert_current: Callable[[], None]
    directory: str
    pattern: str
    workspace: Mapping[str, Any]


class NativeFileListFailure(RuntimeError):
    """An authenticated rejection of the original File list operation."""

    def __init__(self, code: str) -> None:
        super().__init__(f"native File list failed ({code})")
        self.code = code


class NativeFileSearchFailure(RuntimeError):
    """An authenticated rejection of the original File search operation."""

    def __init__(self, code: str) -> None:
        super().__init__(f"native File search failed ({code})")
        self.code = code


class NativeFileReadFailure(RuntimeError):
    """An authenticated administrative rejection of an original File read."""

    def __init__(self, code: str) -> None:
        super().__init__(f"native File read failed ({code})")
        self.code = code


class _FilePhysicalError(Exception):
    """Carry an authenticated filesystem error past connection error handling."""

    def __init__(self, error: OSError) -> None:
        super().__init__(str(error))
        self.error = error


@dataclass(frozen=True)
class NativeFileReadRequest:
    """Borrow a live original File read and its selected Workspace binding."""

    context: RequestContext
    runtime_instance: str
    deadline_monotonic: float
    assert_current: Callable[[], None]
    relative_path: str
    workspace: Mapping[str, Any]


ScheduledSourceLedgerOperation = Literal[
    "admit", "recover-source", "bind-source", "has-source", "bind-destination", "finish",
]
_SCHEDULED_SOURCE_LEDGER_WRITES = frozenset({"admit", "bind-source", "bind-destination", "finish"})
_SCHEDULED_SOURCE_LEDGER_READS = frozenset({"recover-source", "has-source"})


@dataclass(frozen=True)
class NativeScheduledSourceLedgerRequest:
    """Borrow the live Calendar adapter for one operation on its source ledger."""

    context: RequestContext
    runtime_instance: str
    deadline_monotonic: float
    assert_current: Callable[[], None]
    caller: CalendarSavedCaller
    operation: ScheduledSourceLedgerOperation
    input: Mapping[str, Any]


JobDispatchStatusOperation = Literal["read", "settle"]


@dataclass(frozen=True)
class NativeJobDispatchStatusFinal:
    """Carry one terminal dispatch row already resolved by the native owner."""

    row: bytes


@dataclass(frozen=True)
class NativeJobDispatchStatusRequest:
    """Borrow the live Broker status invocation and its original row bytes."""

    context: RequestContext
    runtime_instance: str
    deadline_monotonic: float
    assert_current: Callable[[], None]
    operation: JobDispatchStatusOperation
    input: Mapping[str, Any]
    mark_publication_possible: Callable[[], None] | None = None


SavedCalculatorCaller = Literal[
    "ordinary", "side-chat", "calendar", "calendar-manual", "calendar-status",
    "incoming-ordinary", "incoming-calendar", "incoming-calendar-manual",
]


@dataclass(frozen=True)
class NativeSavedCalculatorRequest:
    """Borrow one prepared Full Calculator operation for original settlement."""

    context: RequestContext
    runtime_instance: str
    deadline_monotonic: float
    assert_current: Callable[[], None]
    cancellation_requested: Any
    input: Mapping[str, Any]
    caller: SavedCalculatorCaller = "ordinary"


class NativeSavedCalculatorEvaluationRequest(NativeSavedCalculatorRequest):
    """Borrow the original Broker's dispatched Calculator operation."""


class NativeSavedCalculatorValidationRequest(NativeSavedCalculatorRequest):
    """Borrow the saved Local Executor's expression before tool approval."""


@dataclass(frozen=True)
class NativeSavedCalculatorResult:
    """Receipt for one fully closed original Authority settlement."""

    grant_id: str
    operation_capture_digest: str
    scope: Mapping[str, Any]


SavedLocalChatRole = Literal[
    "generate", "stream", "side-chat-generate", "side-chat-stream",
]
_SIDE_CHAT_LOCAL_ROLES = ("side-chat-generate", "side-chat-stream")
_SAVED_LOCAL_CHAT_ROLES = ("generate", "stream", *_SIDE_CHAT_LOCAL_ROLES)

GatewayProviderSnapshotRole = Literal[
    "gateway-generate", "gateway-stream",
    "gateway-quote-generate", "gateway-quote-stream",
    "side-chat-gateway-generate", "side-chat-gateway-stream",
    "side-chat-gateway-quote-generate", "side-chat-gateway-quote-stream",
]
GatewayProviderHealthRole = Literal[
    "gateway-health-generate", "gateway-health-stream",
    "side-chat-gateway-health-generate", "side-chat-gateway-health-stream",
    "gateway-health-quote-generate", "gateway-health-quote-stream",
    "side-chat-gateway-health-quote-generate", "side-chat-gateway-health-quote-stream",
]
_SIDE_CHAT_GATEWAY_DIRECT_HEALTH_ROLES = (
    "side-chat-gateway-health-generate", "side-chat-gateway-health-stream",
)
GATEWAY_PROVIDER_HEALTH_ROLES: Mapping[
    tuple[bool, ModelResolveRole], GatewayProviderHealthRole
] = MappingProxyType({
    (False, "generate"): "gateway-health-generate",
    (False, "stream"): "gateway-health-stream",
    (True, "generate"): "side-chat-gateway-health-generate",
    (True, "stream"): "side-chat-gateway-health-stream",
    (False, "quote-generate"): "gateway-health-quote-generate",
    (False, "quote-stream"): "gateway-health-quote-stream",
    (True, "quote-generate"): "side-chat-gateway-health-quote-generate",
    (True, "quote-stream"): "side-chat-gateway-health-quote-stream",
})
_GATEWAY_QUOTE_HEALTH_ROLES = frozenset(
    wire_role for (_, role), wire_role in GATEWAY_PROVIDER_HEALTH_ROLES.items()
    if role in ("quote-generate", "quote-stream")
)
ProjectedProviderSnapshotRole = Literal[
    "shell-settings", "model-save", "model-search", "command-datasource",
]
ModelAccessProviderSnapshotRole = Literal["model-access-read", "model-access-catalog"]
ModelAccessProjectionPhase = Literal["policy", "prepare-catalog", "project-catalog"]
WorkflowProviderSnapshotRole = Literal[
    "workflow-text", "workflow-messages", "workflow-audio-transcribe", "workflow-audio-speech",
    "workflow-text-adapter", "workflow-messages-adapter",
]
WorkflowProviderHealthRole = Literal["workflow-health-text", "workflow-health-messages"]
WORKFLOW_PROVIDER_HEALTH_ROLES: Mapping[
    WorkflowProviderSnapshotRole, WorkflowProviderHealthRole
] = MappingProxyType({
    "workflow-text": "workflow-health-text",
    "workflow-messages": "workflow-health-messages",
})
ConversationCompleteHealthRole = Literal["conversation-complete-health"]
CONVERSATION_COMPLETE_HEALTH_ROLE: ConversationCompleteHealthRole = "conversation-complete-health"
ReviewerHealthRole = Literal["reviewer-health-quote", "reviewer-health-generate"]
REVIEWER_HEALTH_ROLES: tuple[ReviewerHealthRole, ...] = (
    "reviewer-health-quote", "reviewer-health-generate",
)
_PROVIDER_HEALTH_ROLES = frozenset((
    *GATEWAY_PROVIDER_HEALTH_ROLES.values(), *WORKFLOW_PROVIDER_HEALTH_ROLES.values(),
    CONVERSATION_COMPLETE_HEALTH_ROLE, *REVIEWER_HEALTH_ROLES,
))
WorkflowSnapshotEntry = Literal[
    "run.advance", "run.cancel", "run.selected", "run.step.execute",
    "run.step.resume", "run.step.retry",
]
ProviderSnapshotRole = (
    SavedLocalChatRole | GatewayProviderSnapshotRole | GatewayProviderHealthRole
    | ProjectedProviderSnapshotRole
    | WorkflowProviderSnapshotRole | WorkflowProviderHealthRole | ModelAccessProviderSnapshotRole
    | ConversationCompleteHealthRole | ReviewerHealthRole
)
_MODEL_ACCESS_PROVIDER_SNAPSHOT_ROLES = ("model-access-read", "model-access-catalog")
_MODEL_ACCESS_PROJECTION_ROLES: Mapping[ModelAccessProjectionPhase, ModelAccessProviderSnapshotRole] = {
    "policy": "model-access-read",
    "prepare-catalog": "model-access-catalog",
    "project-catalog": "model-access-catalog",
}
_WORKFLOW_ADAPTER_PROVIDER_SNAPSHOT_ROLES = ("workflow-text-adapter", "workflow-messages-adapter")
_WORKFLOW_PROVIDER_SNAPSHOT_ROLES = (
    "workflow-text", "workflow-messages", "workflow-audio-transcribe", "workflow-audio-speech",
    *_WORKFLOW_ADAPTER_PROVIDER_SNAPSHOT_ROLES,
)
WORKFLOW_PROVIDER_SNAPSHOT_ENTRIES: tuple[WorkflowSnapshotEntry, ...] = (
    "run.advance", "run.cancel", "run.selected", "run.step.execute",
    "run.step.resume", "run.step.retry",
)
_QUERY_PROVIDER_SNAPSHOT_ROLES = ("model-search", "command-datasource")
_PROJECTED_PROVIDER_SNAPSHOT_ROLES = (
    "shell-settings", "model-save", *_QUERY_PROVIDER_SNAPSHOT_ROLES,
)
GATEWAY_PROVIDER_SNAPSHOT_ROLES: Mapping[
    tuple[bool, ModelResolveRole], GatewayProviderSnapshotRole
] = MappingProxyType({
    (False, "generate"): "gateway-generate",
    (False, "stream"): "gateway-stream",
    (False, "quote-generate"): "gateway-quote-generate",
    (False, "quote-stream"): "gateway-quote-stream",
    (True, "generate"): "side-chat-gateway-generate",
    (True, "stream"): "side-chat-gateway-stream",
    (True, "quote-generate"): "side-chat-gateway-quote-generate",
    (True, "quote-stream"): "side-chat-gateway-quote-stream",
})


@dataclass(frozen=True)
class NativeProviderSnapshotRequest:
    """Borrow the live Registry owner's read from the original Broker."""

    context: RequestContext
    runtime_instance: str
    deadline_monotonic: float
    assert_current: Callable[[], None]
    role: ProviderSnapshotRole
    workflow_entry: WorkflowSnapshotEntry | None = None
    model_access_projection: Mapping[str, Any] | None = None


@dataclass(frozen=True)
class NativeSavedLocalChatRequest:
    """Borrow the saved invocation, local chat input, and live dispatch guard."""

    context: RequestContext
    runtime_instance: str
    deadline_monotonic: float
    assert_current: Callable[[], None]
    role: SavedLocalChatRole
    connection_id: str
    record_revision: int
    endpoint: str
    input: bytes
    assert_dispatch: Callable[[], None]
    mark_dispatch_possible: Callable[[], None]
    compile_request: bool = False
    compile_policy: bool = False


@dataclass(frozen=True)
class NativeSavedTurnSettlementRequest:
    """Borrow the signed Turn invocation and its verified result reference."""

    context: RequestContext
    runtime_instance: str
    deadline_monotonic: float
    assert_current: Callable[[], None]
    caller: SavedTurnOrigin
    turn_id: str
    input_digest: str
    expected_revision: int | None
    result_reference: Mapping[str, Any]
    mark_publication_possible: Callable[[], None]


@dataclass(frozen=True)
class NativeConversationConfirmationRequest:
    """Borrow the completion invocation and its verified durable Turn projection."""

    context: RequestContext
    runtime_instance: str
    deadline_monotonic: float
    assert_current: Callable[[], None]
    caller: SavedTurnOrigin
    terminal: Mapping[str, Any]
    mark_publication_possible: Callable[[], None]


ModelResolveRole = Literal["quote-generate", "quote-stream", "generate", "stream"]
AiPipelineStep = Literal["prepare", "failover"]


@dataclass(frozen=True)
class NativeModelResolveRequest:
    """Borrow the original Model Resolve capture and live guard."""

    context: RequestContext
    runtime_instance: str
    deadline_monotonic: float
    assert_current: Callable[[], None]
    role: ModelResolveRole
    identifier: str


@dataclass(frozen=True)
class NativeAiRoutingRequest:
    """Borrow a live signed Gateway invocation or one of its children."""

    context: RequestContext
    runtime_instance: str
    deadline_monotonic: float
    assert_current: Callable[[], None]
    role: ModelResolveRole
    input: Mapping[str, Any]
    stream_result: bool = False
    usage_cost: bool = False
    tool_intents: bool = False
    pipeline: AiPipelineStep | None = None
    gateway_result: bool = False
    gateway_policy: bool = False
    reviewer_quote_result: bool = False
    reviewer_generate_result: bool = False


_NativeBorrow = (
    NativeProviderPrepareBorrow
    | NativeProviderSnapshotRequest
    | NativeModelSettingsRequest
    | NativeProviderRemotePublicationRequest
    | NativeProviderModelAccessPublicationRequest
    | NativeConversationTitleRequest
    | NativeModelAccessEffectValidationRequest
    | NativeModelSaveRequest
    | NativeUiModelStateRequest
    | NativeUiPreferencesRequest
    | NativeConversationGetRequest
    | NativeConversationListRequest
    | NativeConversationAppendRequest
    | NativeSavedReceiptRequest
    | NativeSavedTurnReadRequest
    | NativeSavedTurnStartRequest
    | NativeSavedTurnCancellationRequest
    | NativeGuidanceStopRequest
    | NativeSavedInputRequest
    | NativeSavedOrchestrationRequest
    | NativeApplicationPresentationRequest
    | NativeUiSettingsViewRequest
    | NativeConversationCompleteRequest
    | NativeWorkflowMessagesRequest
    | NativeShellPolicyRequest
    | NativeMcpGatewayRequest
    | NativeMediaInspectRequest
    | NativeMediaFileReadRequest
    | NativeMediaFileStatRequest
    | NativeFileListRequest
    | NativeFileSearchRequest
    | NativeFileReadRequest
    | NativeScheduledSourceLedgerRequest
    | NativeJobDispatchStatusRequest
    | NativeSavedCalculatorRequest
    | NativeSavedTurnSettlementRequest
    | NativeConversationConfirmationRequest
    | NativeModelResolveRequest
    | NativeAiRoutingRequest
)
_NativeOperation = Literal[
    "conversation_title_update",
    "provider_remote_publication", "provider_model_access_publication",
    "model_access_effect_validation",
    "provider_prepare", "provider_snapshot", "model_list", "model_save", "ui_model_state",
    "ui_preferences",
    "conversation_get",
    "conversation_list", "conversation_receipt", "model_resolve", "turn_start",
    "turn_cancellation", "guidance_stop", "turn_settlement", "saved_input",
    "conversation_confirmation", "conversation_append", "saved_orchestration", "ai_route",
    "application_presentation", "conversation_complete", "workflow_messages", "shell_policy",
    "scheduled_source_ledger", "mcp_gateway", "media_inspect", "file_list",
    "file_read", "file_search", "ui_settings_view", "saved_calculator",
]


@dataclass(frozen=True)
class _Launcher:
    address: bytes
    pid: int
    start_identity: str

    def assert_parent(self) -> None:
        if os.getppid() != self.pid:
            raise PermissionError("native Provider preparation Launcher changed")

    def assert_start(self) -> None:
        self.assert_parent()
        identity = process_start_identity(self.pid)
        if identity.state != "live" or identity.identity != self.start_identity:
            raise PermissionError("native Provider preparation Launcher changed")


@dataclass(frozen=True)
class NativeSavedLocalChatExecutor:
    """Use the local chat capabilities captured from the managed Launcher."""

    _launcher: _Launcher
    _project_response: bool
    supports_request_compilation: bool
    supports_policy_compilation: bool = False
    supports_side_chat: bool = False

    def __call__(
        self, borrow: NativeSavedLocalChatRequest,
    ) -> bytes | dict[str, Any]:
        """Exchange one request in its negotiated input form."""
        if borrow.role in _SIDE_CHAT_LOCAL_ROLES and not self.supports_side_chat:
            raise NativeProviderPrepareUnavailable(
                "Launcher does not support Side Chat",
            )
        if borrow.compile_request and not self.supports_request_compilation:
            raise NativeSavedLocalChatFailure("invalid")
        if borrow.compile_policy and not self.supports_policy_compilation:
            raise NativeSavedLocalChatFailure("invalid")
        return _invoke_saved_local_chat(
            self._launcher, borrow, project_response=self._project_response,
        )


@lru_cache(maxsize=1)
def _getpeereid() -> Any:
    getpeereid = ctypes.CDLL("/usr/lib/libSystem.B.dylib").getpeereid
    getpeereid.argtypes = [
        ctypes.c_int,
        ctypes.POINTER(ctypes.c_uint32),
        ctypes.POINTER(ctypes.c_uint32),
    ]
    getpeereid.restype = ctypes.c_int
    return getpeereid


def _authenticate(connection: socket.socket, launcher: _Launcher) -> None:
    uid, gid = ctypes.c_uint32(), ctypes.c_uint32()
    peer_error = "native Provider preparation peer could not be verified"
    try:
        getpeereid = _getpeereid()
        result = getpeereid(connection.fileno(), ctypes.byref(uid), ctypes.byref(gid))
        pid_bytes = connection.getsockopt(_SOL_LOCAL, _LOCAL_PEERPID, 4)
        pid = struct.unpack("=i", pid_bytes)[0]
    except (AttributeError, OSError, struct.error):
        raise PermissionError(peer_error) from None
    if result != 0 or uid.value != os.geteuid() or pid != launcher.pid:
        raise PermissionError(peer_error)
    launcher.assert_start()


def _capture_launcher() -> _Launcher | None:
    if sys.platform != "darwin":
        return None
    address_env = os.environ.get(_SOCKET_ENV)
    owner_env = os.environ.get(_OWNER_ENV)
    if address_env is None and owner_env is None:
        return None
    address = os.fsencode(address_env or "")
    owner = _OWNER.fullmatch(owner_env or "")
    if (
        owner is None
        or not address.startswith(b"/")
        or len(address) > _SOCKET_PATH_MAX
        or b"\0" in address
    ):
        raise _ProtocolError("native Provider preparation launch binding is invalid")
    pid, seconds, microseconds = map(int, owner.groups())
    if not (1 < pid <= (1 << 31) - 1 and 0 < seconds <= _U64_MAX):
        raise _ProtocolError("native Provider preparation launch binding is invalid")
    return _Launcher(address, pid, f"darwin:{pid}:{seconds}:{microseconds:06d}")


def capture_launcher_conversation_title_writer() -> (
    Callable[[NativeConversationTitleRequest], Mapping[str, Any]] | None
):
    """Capture only the managed Launcher's signed title publication ABI."""
    if os.environ.get(_CONVERSATION_TITLE_ENV) != "1":
        return None
    launcher = _capture_launcher()
    if launcher is None:
        return None
    return partial(_invoke, launcher, operation="conversation_title_update")


def capture_launcher_provider_remote_publication() -> (
    Callable[[NativeProviderRemotePublicationRequest], Mapping[str, Any]] | None
):
    """Capture only the signed Launcher's explicit post-ACK publication ABI."""
    if os.environ.get(_PROVIDER_REMOTE_PUBLICATION_ENV) != "1":
        return None
    launcher = _capture_launcher()
    if launcher is None:
        return None

    def publish(borrow: NativeProviderRemotePublicationRequest) -> Mapping[str, Any]:
        return _invoke(launcher, borrow, operation="provider_remote_publication")

    return publish


def capture_launcher_provider_model_access_publication() -> (
    Callable[[NativeProviderModelAccessPublicationRequest], Mapping[str, Any]] | None
):
    """Select the managed Launcher's signed Model Access publication ABI."""
    if os.environ.get(_PROVIDER_MODEL_ACCESS_PUBLICATION_ENV) != "1":
        return None
    launcher = _capture_launcher()
    if launcher is None:
        return None
    return partial(_invoke, launcher, operation="provider_model_access_publication")


def capture_launcher_model_access_effect_validator() -> (
    Callable[[NativeModelAccessEffectValidationRequest], Mapping[str, Any]] | None
):
    """Select only the signed Launcher's advertised validation ABI."""
    if os.environ.get(_MODEL_ACCESS_EFFECT_VALIDATION_ENV) != "1":
        return None
    launcher = _capture_launcher()
    if launcher is None:
        return None
    def validate(
        borrow: NativeModelAccessEffectValidationRequest,
    ) -> Mapping[str, Any]:
        return _invoke(launcher, borrow, operation="model_access_effect_validation")

    return validate


def capture_launcher_provider_prepare_planner() -> NativeProviderPreparePlanner | None:
    """Capture the managed Launcher's fixed endpoint when the Host is composed."""
    launcher = _capture_launcher()
    if launcher is None:
        return None
    return NativeProviderPreparePlanner(
        MINIMUM_PREPARE_MEMORY, partial(_invoke, launcher, operation="provider_prepare"),
        supports_public_prepare=os.environ.get(_PROVIDER_PUBLIC_PREPARE_ENV) == "1",
    )


@dataclass(frozen=True)
class _LauncherProviderSnapshot:
    launcher: _Launcher
    supports_gateway: bool
    supports_projected: bool
    supports_query: bool
    supports_workflow: bool
    supports_workflow_adapter: bool
    supports_model_access: bool
    supports_model_access_projection: bool
    supports_gateway_health: bool = False
    supports_side_chat_gateway_health: bool = False
    supports_gateway_quote_health: bool = False
    supports_workflow_health: bool = False
    supports_conversation_complete_health: bool = False
    supports_reviewer_health: bool = False
    supports_raw_snapshot: bool = True

    def __call__(self, request: NativeProviderSnapshotRequest) -> Mapping[str, Any]:
        if (
            (not self.supports_raw_snapshot and request.role not in _PROVIDER_HEALTH_ROLES)
            or (not self.supports_gateway
             and request.role in GATEWAY_PROVIDER_SNAPSHOT_ROLES.values())
            or (not self.supports_gateway_health
                and request.role in GATEWAY_PROVIDER_HEALTH_ROLES.values())
            or (not self.supports_side_chat_gateway_health
                and request.role in _SIDE_CHAT_GATEWAY_DIRECT_HEALTH_ROLES)
            or (not self.supports_gateway_quote_health
                and request.role in _GATEWAY_QUOTE_HEALTH_ROLES)
            or (not self.supports_projected
                and request.role in _PROJECTED_PROVIDER_SNAPSHOT_ROLES)
            or (not self.supports_query
                and request.role in _QUERY_PROVIDER_SNAPSHOT_ROLES)
            or (not self.supports_workflow
                and request.role in _WORKFLOW_PROVIDER_SNAPSHOT_ROLES)
            or (not self.supports_workflow_health
                and request.role in WORKFLOW_PROVIDER_HEALTH_ROLES.values())
            or (not self.supports_conversation_complete_health
                and request.role == CONVERSATION_COMPLETE_HEALTH_ROLE)
            or (not self.supports_reviewer_health and request.role in REVIEWER_HEALTH_ROLES)
            or (not self.supports_workflow_adapter
                and request.role in _WORKFLOW_ADAPTER_PROVIDER_SNAPSHOT_ROLES)
            or (not self.supports_model_access
                and request.role in _MODEL_ACCESS_PROVIDER_SNAPSHOT_ROLES)
            or (not self.supports_model_access_projection
                and request.model_access_projection is not None)
        ):
            raise NativeProviderPrepareUnavailable("native Registry read role is unavailable")
        return _invoke(self.launcher, request, operation="provider_snapshot")


def capture_launcher_provider_snapshot_reader() -> _LauncherProviderSnapshot | None:
    """Capture the managed endpoint's exact Provider owner read capability."""
    version = os.environ.get(_PROVIDER_SNAPSHOT_ENV, "")
    raw_snapshot = version not in ("12-health-only", "13-health-only", "14-health-only")
    if raw_snapshot:
        if re.fullmatch(r"[1-9]|1[0-4]", version) is None:
            return None
        level = int(version)
    else:
        level = int(version.removesuffix("-health-only"))
    launcher = _capture_launcher()
    if launcher is None:
        return None
    return _LauncherProviderSnapshot(
        launcher,
        supports_gateway=raw_snapshot and level >= 2,
        supports_projected=raw_snapshot and level >= 3,
        supports_query=raw_snapshot and level >= 4,
        supports_workflow=raw_snapshot and level >= 5,
        supports_workflow_adapter=raw_snapshot and level >= 6,
        supports_model_access=raw_snapshot and level >= 7,
        supports_model_access_projection=raw_snapshot and level >= 8,
        supports_gateway_health=level >= 9,
        supports_side_chat_gateway_health=level >= 10,
        supports_gateway_quote_health=level >= 11,
        supports_workflow_health=level >= 12,
        supports_conversation_complete_health=level >= 13,
        supports_reviewer_health=level == 14,
        supports_raw_snapshot=raw_snapshot,
    )


def capture_launcher_model_settings_reader() -> (
    Callable[[NativeModelSettingsRequest], Mapping[str, Any]] | None
):
    """Capture the managed Launcher's fixed endpoint for model settings reads."""
    launcher = _capture_launcher()
    if launcher is None:
        return None
    return partial(_invoke, launcher, operation="model_list")


def capture_launcher_ui_model_state_transport() -> (
    Callable[[NativeUiModelStateRequest], Mapping[str, Any]] | None
):
    """Capture the receipt-backed Launcher UI Model State operation, if offered."""
    if os.environ.get(_UI_MODEL_STATE_ENV) != "1":
        return None
    launcher = _capture_launcher()
    if launcher is None:
        return None
    return partial(_invoke, launcher, operation="ui_model_state")


def capture_launcher_ui_preferences_transport() -> (
    Callable[[NativeUiPreferencesRequest], Mapping[str, Any]] | None
):
    """Capture the managed Launcher's fixed UI Preferences write endpoint."""
    if os.environ.get(_UI_PREFERENCES_ENV) != "1":
        return None
    launcher = _capture_launcher()
    if launcher is None:
        return None
    return partial(_invoke, launcher, operation="ui_preferences")


@dataclass(frozen=True)
class _LauncherConversationGet:
    launcher: _Launcher
    supports_linked_parent: bool
    supports_linked_recheck: bool
    supports_list: bool
    supports_list_presentation: bool = False
    supports_get_presentation: bool = False

    def __call__(
        self, borrow: NativeConversationGetRequest | NativeConversationListRequest,
    ) -> Mapping[str, Any]:
        if isinstance(borrow, NativeConversationListRequest):
            if not self.supports_list:
                raise _ProtocolError("native Conversation list is unavailable")
            if (
                borrow.receive_presentation is not None
                and not self.supports_list_presentation
            ):
                borrow = replace(borrow, receive_presentation=None)
            return _invoke(self.launcher, borrow, operation="conversation_list")
        if borrow.receive_presentation is not None:
            if (
                not callable(borrow.receive_presentation)
                or borrow.caller != "shell"
                or borrow.linked_parent is not None
            ):
                raise _ProtocolError(
                    "native Conversation GET presentation request is invalid",
                )
            if not self.supports_get_presentation:
                borrow = replace(borrow, receive_presentation=None)
        linked = borrow.linked_parent
        if linked is not None:
            if not self.supports_linked_parent:
                raise _ProtocolError("native linked Conversation GET is unavailable")
            if (
                getattr(linked, "mode", None) in (
                    "retain-for-recheck", "recheck-child", "recheck-parent",
                )
                and not self.supports_linked_recheck
            ):
                raise _ProtocolError("native linked Conversation recheck is unavailable")
        return _invoke(self.launcher, borrow, operation="conversation_get")


def capture_launcher_conversation_get_reader() -> _LauncherConversationGet | None:
    """Capture the managed Launcher's fixed endpoint for a conversation read."""
    launcher = _capture_launcher()
    if launcher is None:
        return None
    version = os.environ.get(_LINKED_CONVERSATION_READ_ENV)
    return _LauncherConversationGet(
        launcher,
        supports_linked_parent=version in ("1", "2", "3", "4", "5"),
        supports_linked_recheck=version in ("2", "3", "4", "5"),
        supports_list=version in (
            "3", "3-list-only", "4", "4-list-only", "5", "5-list-only",
        ),
        supports_list_presentation=version in (
            "4", "4-list-only", "5", "5-list-only",
        ),
        supports_get_presentation=version in ("5", "5-list-only"),
    )


def capture_launcher_conversation_append_writer() -> (
    Callable[[NativeConversationAppendRequest], Mapping[str, Any]] | None
):
    """Capture the managed Launcher's fixed endpoint for a saved append."""
    return _capture_conversation_append_writer(_APPEND_ENV)


def capture_launcher_side_chat_conversation_append_writer() -> (
    Callable[[NativeConversationAppendRequest], Mapping[str, Any]] | None
):
    """Capture the independently admitted Side Chat append endpoint."""
    return _capture_conversation_append_writer(_SIDE_CHAT_APPEND_ENV)


def _capture_conversation_append_writer(
    environment: str,
) -> Callable[[NativeConversationAppendRequest], Mapping[str, Any]] | None:
    if os.environ.get(environment) != "1":
        return None
    launcher = _capture_launcher()
    if launcher is None:
        return None
    return partial(_invoke, launcher, operation="conversation_append")


def capture_launcher_saved_receipt_reader() -> (
    Callable[[NativeSavedReceiptRequest], Mapping[str, Any]] | None
):
    """Capture the managed Launcher's fixed endpoint for a saved receipt lookup."""
    launcher = _capture_launcher()
    if launcher is None:
        return None
    return partial(_invoke, launcher, operation="conversation_receipt")


def capture_launcher_saved_turn_reader() -> (
    Callable[[NativeSavedTurnReadRequest], dict[str, Any] | None] | None
):
    """Capture the managed Launcher's opted-in endpoint for saved Turn reads."""
    if os.environ.get(_SAVED_TURN_READ_ENV) != "1":
        return None
    launcher = _capture_launcher()
    if launcher is None:
        return None

    def read(borrow: NativeSavedTurnReadRequest) -> dict[str, Any] | None:
        return _invoke(launcher, borrow, operation="turn_read")

    return read


def capture_launcher_saved_input_writer(caller: SavedInputCaller = "saved-turn") -> (
    Callable[[NativeSavedInputRequest], Mapping[str, Any]] | None
):
    """Capture the managed Launcher's Saved Input endpoint for the signed caller."""
    if caller == "saved-turn":
        marker = _SAVED_INPUT_ENV
    elif caller == "calendar":
        marker = _CALENDAR_SAVED_INPUT_ENV
    elif caller == "calendar-manual":
        marker = _CALENDAR_MANUAL_SAVED_INPUT_ENV
    elif caller == "calendar-status":
        marker = _CALENDAR_STATUS_SAVED_INPUT_ENV
    else:
        raise _ProtocolError("native Saved Turn input caller is invalid")
    if os.environ.get(marker) != "1":
        return None
    launcher = _capture_launcher()
    if launcher is None:
        return None

    def write(borrow: NativeSavedInputRequest) -> Mapping[str, Any]:
        if borrow.caller != caller:
            raise _ProtocolError("native Saved Turn input caller differs from capture")
        return _invoke(launcher, borrow, operation="saved_input")

    return write


def capture_launcher_saved_orchestration_step() -> (
    Callable[[NativeSavedOrchestrationRequest], Mapping[str, Any]] | None
):
    """Capture the managed Launcher's opted-in endpoint for pure saved steps."""
    if os.environ.get(_SAVED_ORCHESTRATION_ENV) != "1":
        return None
    return _capture_saved_orchestration_step("saved-turn")


def capture_launcher_calendar_saved_orchestration_step() -> (
    Callable[[NativeSavedOrchestrationRequest], Mapping[str, Any]] | None
):
    """Capture the launcher-attested pure step for automatic Calendar dispatch."""
    return _capture_calendar_saved_orchestration_step("calendar")


def capture_launcher_manual_calendar_saved_orchestration_step() -> (
    Callable[[NativeSavedOrchestrationRequest], Mapping[str, Any]] | None
):
    """Capture the launcher-attested pure step for a manual Calendar dispatch."""
    return _capture_calendar_saved_orchestration_step("calendar-manual")


def capture_launcher_calendar_status_saved_orchestration_step() -> (
    Callable[[NativeSavedOrchestrationRequest], Mapping[str, Any]] | None
):
    """Capture the launcher-attested pure step for an expired Calendar occurrence."""
    return _capture_calendar_saved_orchestration_step("calendar-status")


def _capture_calendar_saved_orchestration_step(
    caller: CalendarSavedCaller,
) -> Callable[[NativeSavedOrchestrationRequest], Mapping[str, Any]] | None:
    manifest = os.environ.get(_CALENDAR_ORCHESTRATION_MARKERS[caller])
    if manifest is None or _TURN_INPUT_DIGEST.fullmatch(manifest) is None:
        return None
    return _capture_saved_orchestration_step(caller)


def _capture_saved_orchestration_step(
    caller: SavedOrchestrationCaller,
) -> Callable[[NativeSavedOrchestrationRequest], Mapping[str, Any]] | None:
    launcher = _capture_launcher()
    if launcher is None:
        return None

    def step(borrow: NativeSavedOrchestrationRequest) -> Mapping[str, Any]:
        if type(borrow.caller) is not str or borrow.caller != caller:
            raise _ProtocolError("native Saved Orchestration caller differs from capture")
        return _invoke(launcher, borrow, operation="saved_orchestration")

    return step


def capture_launcher_application_presentation() -> (
    tuple[str, Callable[[NativeApplicationPresentationRequest], dict[str, Any]]] | None
):
    """Capture the Launcher-attested presentation manifest and authenticated port."""
    manifest = os.environ.get(_APPLICATION_PRESENTATION_ENV)
    if manifest is None or _TURN_INPUT_DIGEST.fullmatch(manifest) is None:
        return None
    launcher = _capture_launcher()
    if launcher is None:
        return None
    return manifest, partial(_invoke, launcher, operation="application_presentation")


def capture_launcher_ui_settings_view_transports() -> (
    Mapping[str, NativeUiSettingsViewTransport]
):
    """Capture only the Settings view roles attested by the Launcher."""

    roles = tuple(os.environ.get(_UI_SETTINGS_VIEW_ENV, "").split(","))
    if roles != tuple(role for role in _UI_SETTINGS_VIEW_ROLES if role in roles):
        return MappingProxyType({})
    launcher = _capture_launcher()
    if launcher is None:
        return MappingProxyType({})

    def capture_role(role: str) -> NativeUiSettingsViewTransport:
        def transport(
            borrow: NativeUiSettingsViewRequest,
        ) -> Mapping[str, Any]:
            if type(borrow) is not NativeUiSettingsViewRequest or borrow.role != role:
                raise NativeUiSettingsViewFailure("invalid")
            return _invoke(launcher, borrow, operation="ui_settings_view")

        return transport

    return MappingProxyType({role: capture_role(role) for role in roles})


def capture_launcher_conversation_complete() -> (
    tuple[str, Callable[[NativeConversationCompleteRequest], dict[str, Any]]] | None
):
    """Capture the Launcher-attested Conversation manifest and authenticated port."""
    manifest = os.environ.get(_CONVERSATION_COMPLETE_ENV)
    if manifest is None or _TURN_INPUT_DIGEST.fullmatch(manifest) is None:
        return None
    launcher = _capture_launcher()
    if launcher is None:
        return None
    return manifest, partial(_invoke, launcher, operation="conversation_complete")


def capture_launcher_workflow_messages() -> (
    tuple[str, Callable[[NativeWorkflowMessagesRequest], dict[str, Any]]] | None
):
    """Capture the managed Launcher's admitted Workflow message builder."""
    manifest = os.environ.get(_WORKFLOW_MESSAGES_ENV)
    if manifest is None or _TURN_INPUT_DIGEST.fullmatch(manifest) is None:
        return None
    launcher = _capture_launcher()
    if launcher is None:
        return None
    return manifest, partial(_invoke, launcher, operation="workflow_messages")


def capture_launcher_shell_policy() -> (
    tuple[str, Callable[[NativeShellPolicyRequest], dict[str, Any]]] | None
):
    """Capture the managed Launcher's admitted Shell policy manifest and port."""
    manifest = os.environ.get(_SHELL_POLICY_ENV)
    if manifest is None or _TURN_INPUT_DIGEST.fullmatch(manifest) is None:
        return None
    launcher = _capture_launcher()
    if launcher is None:
        return None
    return manifest, partial(_invoke, launcher, operation="shell_policy")


def capture_launcher_mcp_gateway() -> (
    tuple[str, Callable[[NativeMcpGatewayRequest], dict[str, Any]]] | None
):
    """Capture the managed Launcher's admitted MCP Gateway manifest and port."""
    manifest = os.environ.get(_MCP_GATEWAY_ENV)
    if manifest is None or _TURN_INPUT_DIGEST.fullmatch(manifest) is None:
        return None
    launcher = _capture_launcher()
    if launcher is None:
        return None
    return manifest, partial(_invoke, launcher, operation="mcp_gateway")


def capture_launcher_media_inspect() -> (
    tuple[str, Callable[[NativeMediaInspectRequest], str]] | None
):
    """Capture the admitted Media Inspect manifest and opaque UTF-8 transport."""
    capture = _capture_media_launcher(_MEDIA_INSPECT_ENV)
    if capture is None:
        return None
    manifest, launcher = capture
    return manifest, partial(_invoke, launcher, operation="media_inspect")


def capture_launcher_media_file_read() -> (
    tuple[str, Callable[[NativeMediaFileReadRequest], tuple[bytes, int]]] | None
):
    """Capture the private binary reply role of the admitted Media transport."""
    capture = _capture_media_launcher(_MEDIA_FILE_READ_ENV)
    if capture is None:
        return None
    manifest, launcher = capture
    return manifest, partial(_invoke, launcher, operation="media_inspect")


def capture_launcher_media_file_stat() -> (
    tuple[str, Callable[[NativeMediaFileStatRequest], NativeMediaFileStat]] | None
):
    """Capture the manifest of the private descriptor-stat phase."""
    capture = _capture_media_launcher(_MEDIA_FILE_STAT_ENV)
    if capture is None:
        return None
    manifest, launcher = capture
    return manifest, partial(_invoke, launcher, operation="media_inspect")


def capture_launcher_file_list() -> (
    tuple[str, Callable[[NativeFileListRequest], dict[str, Any]]] | None
):
    """Capture the admitted private binary transport for one original File list."""
    manifest = os.environ.get(_FILE_LIST_ENV)
    if manifest is None or _TURN_INPUT_DIGEST.fullmatch(manifest) is None:
        return None
    launcher = _capture_launcher()
    if launcher is None:
        return None
    return manifest, partial(_invoke, launcher, operation="file_list")


def capture_launcher_file_search() -> (
    tuple[str, Callable[[NativeFileSearchRequest], dict[str, Any]]] | None
):
    """Capture the admitted private binary transport for one original File search."""
    manifest = os.environ.get(_FILE_SEARCH_ENV)
    if manifest is None or _TURN_INPUT_DIGEST.fullmatch(manifest) is None:
        return None
    launcher = _capture_launcher()
    if launcher is None:
        return None
    return manifest, partial(_invoke, launcher, operation="file_search")


def capture_launcher_file_read() -> (
    tuple[str, Callable[[NativeFileReadRequest], tuple[bytes, int]]] | None
):
    """Capture the admitted private binary transport for one original File read."""
    manifest = os.environ.get(_FILE_READ_ENV)
    if manifest is None or _TURN_INPUT_DIGEST.fullmatch(manifest) is None:
        return None
    launcher = _capture_launcher()
    if launcher is None:
        return None
    return manifest, partial(_invoke, launcher, operation="file_read")


def _capture_media_launcher(marker: str) -> tuple[str, _Launcher] | None:
    manifest = os.environ.get(marker)
    if manifest is None or _TURN_INPUT_DIGEST.fullmatch(manifest) is None:
        return None
    launcher = _capture_launcher()
    if launcher is None:
        return None
    return manifest, launcher


def capture_launcher_scheduled_source_ledger(
    caller: CalendarSavedCaller,
) -> Callable[[NativeScheduledSourceLedgerRequest], dict[str, Any]] | None:
    """Capture this Calendar role's managed ledger transport."""
    marker = _SCHEDULED_SOURCE_LEDGER_ROLE_MARKERS[caller]
    if os.environ.get(_SCHEDULED_SOURCE_LEDGER_ENV) != "1" or os.environ.get(marker) != "1":
        return None
    launcher = _capture_launcher()
    if launcher is None:
        return None

    def invoke(borrow: NativeScheduledSourceLedgerRequest) -> dict[str, Any]:
        if borrow.caller != caller:
            raise _ProtocolError("native Calendar source ledger caller differs from capture")
        return _invoke(launcher, borrow, operation="scheduled_source_ledger")

    return invoke


def capture_launcher_job_dispatch_status() -> (
    Callable[
        [NativeJobDispatchStatusRequest], bytes | None | NativeJobDispatchStatusFinal
    ] | None
):
    """Capture the managed Launcher's dedicated Broker status transport."""
    if os.environ.get(_JOB_DISPATCH_STATUS_ENV) != "1":
        return None
    launcher = _capture_launcher()
    if launcher is None:
        return None
    return partial(_invoke, launcher, operation="job_dispatch_status")


def capture_launcher_saved_calculator_settler() -> (
    Callable[[NativeSavedCalculatorRequest], NativeSavedCalculatorResult] | None
):
    """Capture the Launcher role once; selected but unusable roles fail closed."""
    if os.environ.get(_SAVED_CALCULATOR_ENV) != "1":
        return None
    try:
        launcher = _capture_launcher()
    except Exception:
        launcher = None
    if launcher is None:
        def unavailable(
            borrow: NativeSavedCalculatorRequest,
        ) -> NativeSavedCalculatorResult:
            if type(borrow) is not NativeSavedCalculatorRequest:
                raise NativeSavedCalculatorFailure("invalid")
            raise NativeSavedCalculatorFailure("unavailable")

        return unavailable

    def settle(borrow: NativeSavedCalculatorRequest) -> NativeSavedCalculatorResult:
        if type(borrow) is not NativeSavedCalculatorRequest:
            raise NativeSavedCalculatorFailure("invalid")
        try:
            return _invoke(launcher, borrow, operation="saved_calculator")
        except (
            NativeSavedCalculatorFailure,
            NativeSavedCalculatorPublicationUnconfirmed,
        ):
            raise
        except Exception as error:
            if borrow.cancellation_requested.is_set() or isinstance(
                error, TimeoutError,
            ):
                raise NativeSavedCalculatorFailure("cancelled") from None
            if isinstance(error, PermissionError):
                raise NativeSavedCalculatorFailure("denied") from None
            raise NativeSavedCalculatorFailure("unavailable") from None

    return settle


def capture_launcher_saved_calculator_wasm() -> (
    tuple[
        str,
        Callable[[NativeSavedCalculatorEvaluationRequest], dict[str, Any]],
        Callable[[NativeSavedCalculatorValidationRequest], None],
    ] | None
):
    """Capture the verified Pack, evaluation port, and prior validation port."""
    manifest = os.environ.get(_SAVED_CALCULATOR_WASM_ENV)
    if manifest is None:
        return None
    if _TURN_INPUT_DIGEST.fullmatch(manifest) is None:
        raise _ProtocolError("native saved Calculator manifest is invalid")
    launcher = _capture_launcher()
    if launcher is None:
        raise _ProtocolError("native saved Calculator Wasm is unavailable")

    def evaluate(borrow: NativeSavedCalculatorEvaluationRequest) -> dict[str, Any]:
        if type(borrow) is not NativeSavedCalculatorEvaluationRequest:
            raise NativeSavedCalculatorFailure("invalid")
        return _invoke(launcher, borrow, operation="saved_calculator")

    def validate(borrow: NativeSavedCalculatorValidationRequest) -> None:
        if type(borrow) is not NativeSavedCalculatorValidationRequest:
            raise NativeSavedCalculatorFailure("invalid")
        reply = _invoke(launcher, borrow, operation="saved_calculator")
        if reply["error"] is not None:
            raise ValueError(reply["error"])

    return manifest, evaluate, validate


def capture_launcher_side_chat_calculator() -> bool:
    """Read the packaged Host marker for the independently verified Side Chat lane."""
    return os.environ.get(_SIDE_CHAT_CALCULATOR_ENV) == "1"


def capture_launcher_calendar_calculator(caller: CalendarSavedCaller = "calendar") -> bool:
    """Read the packaged Host marker for one Calendar Calculator caller."""
    marker = _CALENDAR_CALCULATOR_ROLE_MARKERS.get(caller)
    if marker is None:
        raise ValueError("native Calendar Calculator caller is invalid")
    return os.environ.get(marker) == "1"


def capture_launcher_incoming_ordinary_calculator() -> bool:
    """Read the independent incoming ordinary-chat Calculator role marker."""
    return os.environ.get(_INCOMING_ORDINARY_CALCULATOR_ENV) == "1"


def capture_launcher_incoming_calendar_calculator(
    caller: Literal["calendar", "calendar-manual"] = "calendar",
) -> bool:
    """Read one independently verified incoming Calendar Calculator role."""
    marker = _INCOMING_CALENDAR_CALCULATOR_ROLE_MARKERS.get(caller)
    if marker is None:
        raise ValueError("native incoming Calendar Calculator caller is invalid")
    return os.environ.get(marker) == "1"


def capture_launcher_ai_routing_evaluator() -> (
    Callable[[NativeAiRoutingRequest], Mapping[str, Any]] | None
):
    """Capture the managed Launcher's opted-in endpoint for saved AI routing."""
    if os.environ.get(_AI_ROUTING_ENV) != "1":
        return None
    launcher = _capture_launcher()
    if launcher is None:
        return None
    return partial(_invoke_ai_route, launcher, stream_result=False)


def capture_launcher_ai_stream_result_normalizer() -> (
    Callable[[NativeAiRoutingRequest], Mapping[str, Any]] | None
):
    """Capture the managed Launcher's opted-in endpoint for stream normalization."""
    if os.environ.get(_AI_STREAM_RESULT_ENV) != "1":
        return None
    launcher = _capture_launcher()
    if launcher is None:
        return None
    return partial(_invoke_ai_route, launcher, stream_result=True)


def capture_launcher_ai_usage_cost_calculator() -> (
    Callable[[NativeAiRoutingRequest], Mapping[str, Any]] | None
):
    """Capture the managed Launcher's opted-in endpoint for Usage Cost."""
    if os.environ.get(_AI_USAGE_COST_ENV) != "1":
        return None
    launcher = _capture_launcher()
    if launcher is None:
        return None
    return partial(_invoke_ai_route, launcher, stream_result=False, usage_cost=True)


def capture_launcher_ai_tool_intents_normalizer() -> (
    Callable[[NativeAiRoutingRequest], Mapping[str, Any]] | None
):
    """Capture the managed Launcher's opted-in endpoint for inert tool intents."""
    if os.environ.get(_AI_TOOL_INTENTS_ENV) != "1":
        return None
    launcher = _capture_launcher()
    if launcher is None:
        return None
    return partial(_invoke_ai_route, launcher, stream_result=False, tool_intents=True)


def capture_launcher_ai_pipeline_evaluator() -> (
    Callable[[NativeAiRoutingRequest], Mapping[str, Any]] | None
):
    """Capture the managed Launcher's opted-in endpoint for pure pipeline steps."""
    if os.environ.get(_AI_PIPELINE_ENV) != "1":
        return None
    launcher = _capture_launcher()
    if launcher is None:
        return None
    return partial(_invoke_ai_route, launcher, stream_result=False, pipeline=True)


def capture_launcher_ai_gateway_result_projector() -> (
    Callable[[NativeAiRoutingRequest], Mapping[str, Any]] | None
):
    """Capture the Launcher's opted-in endpoint for Gateway result projection."""
    if os.environ.get(_AI_GATEWAY_RESULT_ENV) != "1":
        return None
    launcher = _capture_launcher()
    if launcher is None:
        return None
    return partial(_invoke_ai_route, launcher, stream_result=False, gateway_result=True)


def capture_launcher_ai_gateway_quote_result_projector() -> (
    Callable[[NativeAiRoutingRequest], Mapping[str, Any]] | None
):
    """Capture Quote result projection only for a Launcher with the signed role."""
    if os.environ.get(_AI_GATEWAY_QUOTE_RESULT_ENV) != "1":
        return None
    launcher = _capture_launcher()
    if launcher is None:
        return None
    return partial(
        _invoke_ai_route, launcher,
        stream_result=False, gateway_result=True, quote_result=True,
    )


def capture_launcher_ai_gateway_reviewer_quote_result_projector() -> (
    Callable[[NativeAiRoutingRequest], Mapping[str, Any]] | None
):
    """Capture the Launcher transport for the separately signed reviewer quote."""
    if os.environ.get(_AI_GATEWAY_REVIEWER_QUOTE_RESULT_ENV) != "1":
        return None
    launcher = _capture_launcher()
    if launcher is None:
        return None
    return partial(
        _invoke_ai_route, launcher, stream_result=False, reviewer_quote_result=True,
    )


def capture_launcher_ai_gateway_reviewer_generate_result_projector() -> (
    Callable[[NativeAiRoutingRequest], Mapping[str, Any]] | None
):
    """Capture the Launcher transport for separately signed reviewer generation."""
    if os.environ.get(_AI_GATEWAY_REVIEWER_GENERATE_RESULT_ENV) != "1":
        return None
    launcher = _capture_launcher()
    if launcher is None:
        return None
    return partial(
        _invoke_ai_route, launcher, stream_result=False, reviewer_generate_result=True,
    )


def capture_launcher_ai_gateway_policy_projector() -> (
    Callable[[NativeAiRoutingRequest], Mapping[str, Any]] | None
):
    """Capture the Launcher's opted-in endpoint for Gateway model and route policy."""
    if os.environ.get(_AI_GATEWAY_POLICY_ENV) != "1":
        return None
    launcher = _capture_launcher()
    if launcher is None:
        return None
    return partial(_invoke_ai_route, launcher, stream_result=False, gateway_policy=True)


def capture_launcher_saved_local_chat_executor() -> NativeSavedLocalChatExecutor | None:
    """Capture the managed Launcher's opted-in endpoint for local chat."""
    version = os.environ.get(_SAVED_LOCAL_CHAT_ENV)
    if version not in ("1", "2", "3", "4", "5"):
        return None
    launcher = _capture_launcher()
    if launcher is None:
        return None
    return NativeSavedLocalChatExecutor(
        launcher, version in ("2", "3", "4", "5"),
        supports_request_compilation=version in ("3", "4", "5"),
        supports_policy_compilation=version in ("4", "5"),
        supports_side_chat=version == "5",
    )


def is_native_saved_turn_read_identifier(value: object) -> bool:
    """Check that a Turn resource identifier can cross the native wire unchanged."""
    if (
        not isinstance(value, str)
        or not 0 < len(value) <= SAVED_TURN_READ_MAX_ID_CHARS
        or value.strip() != value
    ):
        return False
    try:
        value.encode("utf-8")
    except UnicodeEncodeError:
        return False
    return True


def capture_launcher_saved_turn_start_writer() -> (
    Callable[[NativeSavedTurnStartRequest], Mapping[str, Any]] | None
):
    """Capture the managed Launcher's opted-in endpoint for saved Turn start."""
    return _capture_saved_turn_start_writer(_SAVED_TURN_START_ENV, "saved-turn")


def capture_launcher_side_chat_turn_start_writer() -> (
    Callable[[NativeSavedTurnStartRequest], Mapping[str, Any]] | None
):
    """Capture the independently admitted Side Chat Turn start endpoint."""
    return _capture_saved_turn_start_writer(_SIDE_CHAT_START_ENV, "side-chat")


def capture_launcher_calendar_turn_start_writer() -> (
    Callable[[NativeSavedTurnStartRequest], Mapping[str, Any]] | None
):
    """Capture the endpoint admitted for automatic Calendar turns."""
    return _capture_saved_turn_start_writer(_CALENDAR_START_ENV, "calendar")


def capture_launcher_manual_calendar_turn_start_writer() -> (
    Callable[[NativeSavedTurnStartRequest], Mapping[str, Any]] | None
):
    """Capture the endpoint separately admitted for a manual Calendar trigger."""
    return _capture_saved_turn_start_writer(_CALENDAR_MANUAL_START_ENV, "calendar-manual")


def capture_launcher_calendar_status_turn_start_writer() -> (
    Callable[[NativeSavedTurnStartRequest], Mapping[str, Any]] | None
):
    """Capture the endpoint admitted for persisted Calendar status recovery."""
    return _capture_saved_turn_start_writer(_CALENDAR_STATUS_START_ENV, "calendar-status")


def _capture_saved_turn_start_writer(
    environment: str, caller: SavedTurnStartCaller,
) -> Callable[[NativeSavedTurnStartRequest], Mapping[str, Any]] | None:
    if os.environ.get(environment) != "1":
        return None
    launcher = _capture_launcher()
    if launcher is None:
        return None

    def write(borrow: NativeSavedTurnStartRequest) -> Mapping[str, Any]:
        if borrow.caller != caller:
            raise _ProtocolError("native saved Turn start caller differs from capture")
        return _invoke(launcher, borrow, operation="turn_start")

    return write


def is_native_saved_turn_start_identifier(value: object) -> bool:
    """Check a Turn start identifier against the durable owner's grammar."""
    return _matches(_TURN_IDENTIFIER, value)


def capture_launcher_saved_turn_cancellation_writer() -> (
    Callable[[NativeSavedTurnCancellationRequest], Mapping[str, Any]] | None
):
    """Capture the managed Launcher's opted-in saved Turn stop endpoint."""
    if os.environ.get(_TURN_CANCELLATION_ENV) != "1":
        return None
    launcher = _capture_launcher()
    if launcher is None:
        return None
    return partial(_invoke, launcher, operation="turn_cancellation")


def capture_launcher_guidance_stop_writer() -> (
    Callable[[NativeGuidanceStopRequest], Mapping[str, Any] | None] | None
):
    """Capture the managed Launcher's opted-in linked-guidance stop endpoint."""
    if os.environ.get(_GUIDANCE_STOP_ENV) != "1":
        return None
    launcher = _capture_launcher()
    if launcher is None:
        return None
    return partial(_invoke, launcher, operation="guidance_stop")


def capture_launcher_saved_turn_settlement_writer() -> (
    Callable[[NativeSavedTurnSettlementRequest], Mapping[str, Any]] | None
):
    """Capture the managed Launcher's fixed endpoint for final turn settlement."""
    launcher = _capture_launcher()
    if launcher is None:
        return None
    return partial(_invoke, launcher, operation="turn_settlement")


def capture_launcher_conversation_confirmation_writer() -> (
    Callable[[NativeConversationConfirmationRequest], Mapping[str, Any]] | None
):
    """Capture the managed Launcher's fixed endpoint for Conversation confirmation."""
    launcher = _capture_launcher()
    if launcher is None:
        return None
    return partial(_invoke, launcher, operation="conversation_confirmation")


def capture_launcher_model_resolve_reader() -> (
    Callable[[NativeModelResolveRequest], Mapping[str, Any]] | None
):
    """Capture the managed Launcher's fixed endpoint for a private model read."""
    launcher = _capture_launcher()
    if launcher is None:
        return None
    return partial(_invoke, launcher, operation="model_resolve")


def is_canonical_model_resolve_identifier(value: object) -> bool:
    """Check that an identifier needs no legacy coercion or trimming."""
    return (
        isinstance(value, str)
        and _MODEL_RESOLVE_IDENTIFIER.fullmatch(value) is not None
    )


def model_save_from_environment() -> (
    Callable[[NativeModelSaveRequest], Mapping[str, Any]] | None
):
    """Capture the managed Launcher's fixed endpoint for model settings saves."""
    launcher = _capture_launcher()
    if launcher is None:
        return None
    return partial(_invoke, launcher, operation="model_save")


capture_launcher_model_save_writer = model_save_from_environment


def _workspace_binding_start(
    workspace: Mapping[str, Any], *, operation: str,
) -> dict[str, Any]:
    invalid = f"native {operation} Workspace binding is invalid"
    if not isinstance(workspace, Mapping):
        raise _ProtocolError(invalid)
    binding = dict(workspace)
    if binding.keys() != {
        "workspace_id", "access", "mount_revision", "canonical_root",
        "root_st_dev", "root_st_ino", "root_identity",
    }:
        raise _ProtocolError(invalid)
    root = binding["canonical_root"]
    access = binding["access"]
    if (
        not _matches(_WORKSPACE_ID, binding["workspace_id"])
        or type(access) is not str
        or access != "read_only"
        or not _matches(_WORKSPACE_IDENTITY, binding["root_identity"])
        or type(root) is not str
        or len(root) > _WORKSPACE_ROOT_BYTES
        or not os.path.isabs(root)
        or "\0" in root
    ):
        raise _ProtocolError(invalid)
    for key in ("mount_revision", "root_st_dev", "root_st_ino"):
        value = binding[key]
        if type(value) is not int or not 0 <= value <= _U64_MAX:
            raise _ProtocolError(invalid)
    try:
        root_size = len(root.encode("utf-8"))
    except UnicodeEncodeError:
        raise _ProtocolError(invalid) from None
    if root_size > _WORKSPACE_ROOT_BYTES:
        raise _ProtocolError(invalid)
    return binding


def _media_inspect_workspace_start(workspace: Mapping[str, Any]) -> dict[str, Any]:
    return _workspace_binding_start(workspace, operation="Media Inspect")


def _ui_settings_view_input(
    borrow: NativeUiSettingsViewRequest,
) -> bytes:
    """Encode the presentation child as bounded, finite Python JSON."""

    if (
        not isinstance(borrow.input, Mapping)
        or borrow.input.keys() != {"sections", "definitions"}
        or not isinstance(borrow.input.get("sections"), list)
        or not isinstance(borrow.input.get("definitions"), Mapping)
    ):
        raise NativeUiSettingsViewFailure("invalid")
    try:
        encoded = json.dumps(
            dict(borrow.input), ensure_ascii=False, separators=(",", ":"),
            allow_nan=False,
        ).encode("utf-8")
    except (UnicodeEncodeError, TypeError, ValueError, RecursionError):
        raise NativeUiSettingsViewFailure("invalid") from None
    if len(encoded) > _UI_SETTINGS_VIEW_INPUT_LIMIT:
        raise NativeUiSettingsViewFailure("limit-exceeded")
    return encoded


def _conversation_title_input(borrow: NativeConversationTitleRequest) -> bytes:
    request = borrow.request
    if (
        not isinstance(request, Mapping)
        or set(request) != {
            "conversation_id", "expected_conversation_revision", "patch",
        }
        or not isinstance(request["conversation_id"], str)
        or not request["conversation_id"]
        or type(request["expected_conversation_revision"]) is not int
        or request["expected_conversation_revision"] < 1
        or not isinstance(request["patch"], Mapping)
        or set(request["patch"]) != {"title"}
        or not callable(borrow.mark_publication_possible)
    ):
        raise _ProtocolError("native Conversation title input is invalid")
    encoded = json.dumps(
        dict(request), ensure_ascii=True, separators=(",", ":"), allow_nan=False,
    ).encode("utf-8")
    if len(encoded) > _CONVERSATION_TITLE_LIMIT:
        raise NativeConversationTitleUnsupported(
            "native Conversation title input exceeds its bound",
        )
    return encoded


def _provider_remote_publication_input(
    borrow: NativeProviderRemotePublicationRequest,
) -> bytes:
    """Preserve the original public prepared record and revision JSON DATA."""
    if (
        not isinstance(borrow.prepared_record, Mapping)
        or set(borrow.prepared_record) - {
            "provider_instance_id", "adapter_id", "display_name", "credential_handle",
            "endpoint", "enabled", "data_residency", "health_evidence", "metadata",
            "model_access", "record_revision",
        }
        or borrow.prepared_record.get("credential_handle") is not None
        or not isinstance(borrow.credential_handle, str)
        or not borrow.credential_handle.startswith("credential:")
        or not callable(borrow.mark_publication_possible)
    ):
        raise _ProtocolError("native Provider publication input is invalid")
    encoded = json.dumps({
        "prepared_record": dict(borrow.prepared_record),
        "credential_handle": borrow.credential_handle,
        "expected_revision": borrow.expected_revision,
    }, separators=(",", ":"), allow_nan=False).encode("utf-8")
    if len(encoded) > _PROVIDER_REMOTE_PUBLICATION_LIMIT:
        raise NativeProviderRemotePublicationUnsupported(
            "native Provider publication input exceeds its bound"
        )
    return encoded


def _provider_model_access_publication_input(
    borrow: NativeProviderModelAccessPublicationRequest,
) -> bytes:
    if (
        not isinstance(borrow.provider_instance_id, str)
        or not borrow.provider_instance_id
        or not isinstance(borrow.policy, Mapping)
        or type(borrow.expected_revision) is not int
        or borrow.expected_revision < 0
        or not callable(borrow.mark_publication_possible)
    ):
        raise _ProtocolError("native Model Access publication input is invalid")
    try:
        encoded = json.dumps(
            {
                "provider_instance_id": borrow.provider_instance_id,
                "policy": dict(borrow.policy),
                "expected_revision": borrow.expected_revision,
            },
            separators=(",", ":"),
            allow_nan=False,
        ).encode("utf-8")
    except (TypeError, ValueError, RecursionError):
        raise NativeProviderModelAccessPublicationUnsupported(
            "native Model Access publication input is outside its codec"
        ) from None
    if len(encoded) > _PROVIDER_MODEL_ACCESS_PUBLICATION_LIMIT:
        raise NativeProviderModelAccessPublicationUnsupported(
            "native Model Access publication input exceeds its bound"
        )
    return encoded


def _model_access_effect_validation_input(
    borrow: NativeModelAccessEffectValidationRequest,
) -> bytes:
    """Encode JSON without canonicalizing the legacy numeric value domain."""
    objects = []
    for value in (borrow.request, borrow.plan):
        if not isinstance(value, Mapping):
            raise _ProtocolError("native Model Access validation input is invalid")
        encoded = json.dumps(
            dict(value), separators=(",", ":"), allow_nan=False,
        ).encode("utf-8")
        if len(encoded) > 1024 * 1024:
            raise _ProtocolError("native Model Access validation input exceeds bound")
        objects.append(encoded)
    return b'{"request":' + objects[0] + b',"plan":' + objects[1] + b'}'


def _provider_public_prepare_input(borrow: NativeProviderPrepareBorrow) -> bytes:
    """Encode only the closed public request and original digest after preflight."""
    request = borrow.request
    digest = borrow.public_request_digest
    required = {"connection_name", "protocol", "endpoint"}
    allowed = required | {"catalog_provider_id", "display_name", "capabilities"}
    if (
        digest is None or _TURN_INPUT_DIGEST.fullmatch(digest) is None
        or borrow.frozen_plan is not None
        or not required.issubset(request) or set(request) - allowed
        or request["protocol"] not in ("openai-compatible", "anthropic")
        or any(
            type(value) is not str
            for key, value in request.items() if key != "capabilities"
        )
    ):
        raise _ProtocolError("native public Provider preparation request is invalid")
    public = dict(request)
    if "capabilities" in public:
        if not isinstance(public["capabilities"], tuple) or any(
            type(item) is not str for item in public["capabilities"]
        ):
            raise _ProtocolError(
                "native public Provider preparation scopes are invalid"
            )
        public["capabilities"] = list(public["capabilities"])
    encoded = canonical_json({"request": public, "request_digest": digest})
    if len(encoded) > _JSON_LIMIT:
        raise _ProtocolError(
            "native public Provider preparation input exceeds its bound"
        )
    return encoded


def _start_payload(
    borrow: _NativeBorrow | NativeSavedLocalChatRequest,
    deadline_ns: int,
    *,
    body_input_bytes: int = 0,
    project_local_chat_response: bool = False,
    file_list_workspace: dict[str, Any] | None = None,
    file_search_workspace: dict[str, Any] | None = None,
    file_read_workspace: dict[str, Any] | None = None,
) -> bytes:
    context = borrow.context
    runtime_instance = borrow.runtime_instance
    if (
        not isinstance(runtime_instance, str)
        or _INSTANCE.fullmatch(runtime_instance) is None
        or type(context.security_epoch) is not int
        or not 0 < context.security_epoch <= _U64_MAX
    ):
        raise _ProtocolError("native Provider preparation binding is invalid")
    frame: dict[str, Any] = {
        "identity": {
            "profile_id": context.profile_id,
            "profile_revision": context.profile_revision,
            "activation_id": context.activation_id,
            "plan_digest": context.plan_digest,
        },
        "security_epoch": context.security_epoch,
        "runtime_instance": runtime_instance,
        "deadline_ns": deadline_ns,
    }
    if isinstance(borrow, NativeProviderSnapshotRequest):
        workflow = (
            borrow.role in _WORKFLOW_PROVIDER_SNAPSHOT_ROLES
            or borrow.role in WORKFLOW_PROVIDER_HEALTH_ROLES.values()
        )
        if (
            (workflow and borrow.workflow_entry not in WORKFLOW_PROVIDER_SNAPSHOT_ENTRIES)
            or (not workflow and (
                borrow.workflow_entry is not None
                or (
                    borrow.role not in _SAVED_LOCAL_CHAT_ROLES
                    and borrow.role not in GATEWAY_PROVIDER_SNAPSHOT_ROLES.values()
                    and borrow.role not in _PROVIDER_HEALTH_ROLES
                    and borrow.role not in _PROJECTED_PROVIDER_SNAPSHOT_ROLES
                    and borrow.role not in _MODEL_ACCESS_PROVIDER_SNAPSHOT_ROLES
                )
            ))
        ):
            raise _ProtocolError("native Provider snapshot role is invalid")
        projection = borrow.model_access_projection
        if projection is not None:
            phase = projection.get("phase")
            if (
                type(phase) is not str or _MODEL_ACCESS_PROJECTION_ROLES.get(phase) != borrow.role
                or not 1 <= body_input_bytes <= _OWNER_RESULT_LIMIT
            ):
                raise _ProtocolError("native Model Access projection request is invalid")
            frame["model_access_projection"] = {"phase": phase, "input_bytes": body_input_bytes}
        else:
            frame["provider_snapshot"] = {"role": borrow.role}
            if workflow:
                frame["provider_snapshot"]["entry"] = borrow.workflow_entry
    elif isinstance(borrow, NativeConversationTitleRequest):
        if not 1 <= body_input_bytes <= _CONVERSATION_TITLE_LIMIT:
            raise _ProtocolError("native Conversation title body is invalid")
        frame["conversation_title_update"] = {"input_bytes": body_input_bytes}
    elif isinstance(borrow, NativeProviderRemotePublicationRequest):
        if not 1 <= body_input_bytes <= _PROVIDER_REMOTE_PUBLICATION_LIMIT:
            raise _ProtocolError("native Provider publication body is invalid")
        frame["provider_remote_publication"] = {"input_bytes": body_input_bytes}
    elif isinstance(borrow, NativeProviderModelAccessPublicationRequest):
        if not 1 <= body_input_bytes <= _PROVIDER_MODEL_ACCESS_PUBLICATION_LIMIT:
            raise _ProtocolError("native Model Access publication body is invalid")
        frame["provider_model_access_publication"] = {"input_bytes": body_input_bytes}
    elif isinstance(borrow, NativeModelAccessEffectValidationRequest):
        if not 1 <= body_input_bytes <= _MODEL_ACCESS_EFFECT_VALIDATION_LIMIT:
            raise _ProtocolError("native Model Access validation body is invalid")
        frame["model_access_effect_validation"] = {"input_bytes": body_input_bytes}
    elif isinstance(borrow, NativeModelSettingsRequest):
        frame["model_list"] = {}
    elif isinstance(borrow, NativeModelSaveRequest):
        if not isinstance(borrow.request, Mapping) or not isinstance(
            borrow.provider, Mapping,
        ):
            raise _ProtocolError("native Model Settings save inputs must be objects")
        frame["model_save"] = {
            "request": dict(borrow.request),
            "provider": dict(borrow.provider),
        }
    elif isinstance(borrow, NativeUiModelStateRequest):
        if borrow.method == "read":
            if (
                borrow.request is not None
                or borrow.strategy_catalog is not None
                or borrow.mark_publication_possible is not None
            ):
                raise _ProtocolError("native UI Model State read shape is invalid")
            frame["ui_model_state"] = {"method": "read"}
        elif borrow.method == "write":
            if (
                not isinstance(borrow.request, Mapping)
                or (
                    borrow.strategy_catalog is not None
                    and not isinstance(borrow.strategy_catalog, Mapping)
                )
                or not callable(borrow.mark_publication_possible)
            ):
                raise _ProtocolError("native UI Model State write shape is invalid")
            state_write: dict[str, Any] = {
                "method": "write",
                "request": dict(borrow.request),
            }
            if borrow.strategy_catalog is not None:
                state_write["strategy_catalog"] = dict(borrow.strategy_catalog)
            frame["ui_model_state"] = state_write
        else:
            raise _ProtocolError("native UI Model State method is invalid")
    elif isinstance(borrow, NativeUiPreferencesRequest):
        request = borrow.request
        if (
            not isinstance(request, Mapping)
            or request.keys() != {"changes", "expected_revision"}
            or not isinstance(request.get("changes"), Mapping)
            or type(request.get("expected_revision")) is not int
            or not 0 <= request["expected_revision"] < MAX_SAFE_INTEGER
            or not callable(borrow.confirm_publication)
        ):
            raise _ProtocolError("native UI Preferences request shape is invalid")
        try:
            request_bytes = canonical_json(dict(request))
        except (TypeError, ValueError, RecursionError):
            raise _ProtocolError("native UI Preferences request is invalid") from None
        if len(request_bytes) > _UI_PREFERENCES_REQUEST_LIMIT:
            raise NativeUiPreferencesUnsupported(
                "native UI Preferences request exceeds its local IPC bound",
            )
        frame["ui_preferences"] = {"request": dict(request)}
    elif isinstance(borrow, NativeConversationGetRequest):
        if borrow.caller not in (
            "shell", "saved-turn", "saved-orchestration",
        ) or not isinstance(borrow.conversation_id, str):
            raise _ProtocolError("native Conversation GET inputs are invalid")
        if borrow.receive_presentation is not None and (
            not callable(borrow.receive_presentation)
            or borrow.caller != "shell"
            or borrow.linked_parent is not None
        ):
            raise _ProtocolError(
                "native Conversation GET presentation request is invalid",
            )
        conversation_get: dict[str, Any] = {
            "caller": borrow.caller,
            "conversation_id": borrow.conversation_id,
        }
        if borrow.receive_presentation is not None:
            conversation_get["presentation"] = "conversation_record"
        linked_parent = borrow.linked_parent
        if linked_parent is not None:
            if (
                type(linked_parent) is not NativeConversationLinkedParent
                or linked_parent.mode not in (
                    "retain", "reuse", "retain-for-recheck", "recheck-child",
                    "recheck-parent",
                )
                or not isinstance(linked_parent.nonce, str)
                or _INSTANCE.fullmatch(linked_parent.nonce) is None
                or borrow.caller != "saved-orchestration"
                or not is_native_linked_conversation_identifier(borrow.conversation_id)
            ):
                raise _ProtocolError("native linked Conversation GET inputs are invalid")
            conversation_get["linked_parent"] = {
                "mode": linked_parent.mode,
                "nonce": linked_parent.nonce,
            }
        frame["conversation_get"] = conversation_get
    elif isinstance(borrow, NativeConversationListRequest):
        if (
            borrow.receive_presentation is not None
            and not callable(borrow.receive_presentation)
        ):
            raise _ProtocolError(
                "native Conversation list presentation request is invalid",
            )
        frame["conversation_list"] = (
            {"presentation": "conversation_list"}
            if borrow.receive_presentation is not None else {}
        )
    elif isinstance(borrow, NativeConversationAppendRequest):
        frame["conversation_append"] = _conversation_append_payload(borrow)
    elif isinstance(borrow, NativeSavedReceiptRequest):
        if (
            type(borrow.caller) is not str
            or borrow.caller not in _SAVED_TURN_ORIGINS
            or not isinstance(borrow.turn_id, str)
            or len(borrow.turn_id) > SAVED_RECEIPT_MAX_ID_CHARS
        ):
            raise _ProtocolError("native Saved Receipt lookup inputs are invalid")
        frame["conversation_receipt"] = {
            "caller": borrow.caller,
            "turn_id": borrow.turn_id,
        }
    elif isinstance(borrow, NativeSavedTurnReadRequest):
        if (
            type(borrow.caller) is not str
            or borrow.caller not in _SAVED_TURN_ORIGINS
            or not is_native_saved_turn_read_identifier(borrow.turn_id)
        ):
            raise _ProtocolError("native saved Turn read inputs are invalid")
        frame["turn_read"] = {"caller": borrow.caller, "turn_id": borrow.turn_id}
    elif isinstance(borrow, NativeSavedTurnStartRequest):
        frame["turn_start"] = _turn_start_payload(borrow)
    elif isinstance(borrow, NativeSavedTurnCancellationRequest):
        frame["turn_cancellation"] = _turn_cancellation_payload(borrow)
    elif isinstance(borrow, NativeGuidanceStopRequest):
        frame["guidance_stop"] = _guidance_stop_payload(borrow)
    elif isinstance(borrow, NativeSavedInputRequest):
        if not 0 < body_input_bytes <= MAX_CANONICAL_JSON_BYTES:
            raise _ProtocolError("native Saved Turn input size is invalid")
        if type(borrow.caller) is not str or borrow.caller not in (
            "saved-turn", "calendar", "calendar-manual", "calendar-status",
        ):
            raise _ProtocolError("native Saved Turn input caller is invalid")
        frame["saved_input"] = {
            "mode": "restore" if borrow.accepted is None else "bind",
            "input_bytes": body_input_bytes,
        }
        if borrow.caller != "saved-turn":
            frame["saved_input"]["caller"] = borrow.caller
    elif isinstance(borrow, NativeSavedOrchestrationRequest):
        if not 0 < body_input_bytes <= MAX_CANONICAL_JSON_BYTES:
            raise _ProtocolError("native Saved Orchestration input size is invalid")
        if type(borrow.caller) is not str or (
            borrow.caller != "saved-turn"
            and borrow.caller not in _CALENDAR_ORCHESTRATION_MARKERS
        ):
            raise _ProtocolError("native Saved Orchestration caller is invalid")
        frame["saved_orchestration"] = {"input_bytes": body_input_bytes}
        if borrow.caller != "saved-turn":
            frame["saved_orchestration"]["caller"] = borrow.caller
        source = borrow.calendar_source
        if source is not None:
            if (
                borrow.caller not in _CALENDAR_ORCHESTRATION_MARKERS
                or type(source) is not NativeCalendarSourceBinding
                or not _matches(_CALENDAR_SOURCE_KEY, source.key)
                or not is_native_saved_turn_start_identifier(source.turn_id)
                or not _matches(_TURN_INPUT_DIGEST, source.source_digest)
            ):
                raise _ProtocolError("native Saved Orchestration Calendar source is invalid")
            frame["saved_orchestration"]["calendar_source"] = {
                "key": source.key,
                "turn_id": source.turn_id,
                "source_digest": source.source_digest,
            }
    elif isinstance(borrow, NativeUiSettingsViewRequest):
        if (
            type(borrow.role) is not str
            or borrow.role not in _UI_SETTINGS_VIEW_ROLES
            or type(body_input_bytes) is not int
            or not 0 < body_input_bytes <= _UI_SETTINGS_VIEW_INPUT_LIMIT
        ):
            raise NativeUiSettingsViewFailure("invalid")
        frame["ui_settings_view"] = {
            "role": borrow.role,
            "input_bytes": body_input_bytes,
        }
    elif isinstance(borrow, NativeApplicationPresentationRequest):
        if (
            borrow.role not in ("settings", "catalog", "commands")
            or not 0 < body_input_bytes <= _APPLICATION_PRESENTATION_INPUT_LIMIT
        ):
            raise _ProtocolError("native Application presentation input is invalid")
        frame["application_presentation"] = {
            "role": borrow.role, "input_bytes": body_input_bytes,
        }
    elif isinstance(borrow, NativeConversationCompleteRequest):
        if not 0 < body_input_bytes <= _CONVERSATION_COMPLETE_INPUT_LIMITS.get(
            borrow.phase, 0,
        ):
            raise _ProtocolError("native Conversation phase or input size is invalid")
        frame["conversation_complete"] = {
            "phase": borrow.phase, "input_bytes": body_input_bytes,
        }
    elif isinstance(borrow, NativeWorkflowMessagesRequest):
        if not 0 < body_input_bytes <= _WORKFLOW_MESSAGES_LIMIT:
            raise _ProtocolError("native Workflow messages input size is invalid")
        frame["workflow_messages"] = {"input_bytes": body_input_bytes}
    elif isinstance(borrow, NativeShellPolicyRequest):
        if (
            type(body_input_bytes) is not int
            or not 0 < body_input_bytes <= _SHELL_POLICY_LIMIT
        ):
            raise _ProtocolError("native Shell policy input size is invalid")
        frame["shell_policy"] = {"input_bytes": body_input_bytes}
    elif isinstance(borrow, NativeMcpGatewayRequest):
        if (
            type(borrow.phase) is not str
            or borrow.phase not in _MCP_GATEWAY_INPUT_LIMITS
            or type(body_input_bytes) is not int
            or not 0 < body_input_bytes <= _MCP_GATEWAY_INPUT_LIMITS[borrow.phase]
        ):
            raise _ProtocolError("native MCP Gateway phase or input size is invalid")
        frame["mcp_gateway"] = {
            "phase": borrow.phase, "input_bytes": body_input_bytes,
        }
    elif isinstance(borrow, NativeMediaInspectRequest):
        if (
            type(borrow.phase) is not str
            or borrow.phase not in _MEDIA_INSPECT_INPUT_LIMITS
            or type(body_input_bytes) is not int
            or not 0 < body_input_bytes <= _MEDIA_INSPECT_INPUT_LIMITS[borrow.phase]
        ):
            raise _ProtocolError("native Media Inspect phase or input size is invalid")
        frame["media_inspect"] = {
            "phase": borrow.phase,
            "input_bytes": body_input_bytes,
            "workspace": _media_inspect_workspace_start(borrow.workspace),
        }
    elif isinstance(borrow, _NativeMediaFileRequest):
        if type(body_input_bytes) is not int or not 0 < body_input_bytes <= _MEDIA_FILE_PATH_LIMIT:
            raise _ProtocolError("native Media File path length is invalid")
        frame["media_inspect"] = {
            "phase": borrow.phase,
            "input_bytes": body_input_bytes,
            "workspace": _media_inspect_workspace_start(borrow.workspace),
        }
    elif isinstance(borrow, NativeFileListRequest):
        if (
            type(body_input_bytes) is not int
            or not 0 < body_input_bytes <= _FILE_LIST_DIRECTORY_BYTES
            or type(borrow.recursive) is not bool
        ):
            raise _ProtocolError("native File list input is invalid")
        workspace = (
            file_list_workspace
            if file_list_workspace is not None
            else _workspace_binding_start(borrow.workspace, operation="File list")
        )
        frame["file_list"] = {
            "input_bytes": body_input_bytes,
            "recursive": borrow.recursive,
            "workspace": workspace,
        }
    elif isinstance(borrow, NativeFileSearchRequest):
        if (
            type(body_input_bytes) is not int
            or not 0 < body_input_bytes <= _FILE_SEARCH_INPUT_LIMIT
        ):
            raise _ProtocolError("native File search input is invalid")
        workspace = (
            file_search_workspace
            if file_search_workspace is not None
            else _workspace_binding_start(borrow.workspace, operation="File search")
        )
        frame["file_search"] = {
            "input_bytes": body_input_bytes,
            "workspace": workspace,
        }
    elif isinstance(borrow, NativeFileReadRequest):
        if (
            type(body_input_bytes) is not int
            or not 0 < body_input_bytes <= _FILE_READ_PATH_BYTES
        ):
            raise _ProtocolError("native File read input is invalid")
        workspace = (
            file_read_workspace
            if file_read_workspace is not None
            else _workspace_binding_start(borrow.workspace, operation="File read")
        )
        frame["file_read"] = {
            "input_bytes": body_input_bytes,
            "workspace": workspace,
        }
    elif isinstance(borrow, NativeScheduledSourceLedgerRequest):
        if (
            borrow.caller not in _SCHEDULED_SOURCE_LEDGER_ROLE_MARKERS
            or borrow.operation not in _SCHEDULED_SOURCE_LEDGER_READS | _SCHEDULED_SOURCE_LEDGER_WRITES
            or not 0 < body_input_bytes <= _SCHEDULED_SOURCE_LEDGER_INPUT_LIMIT
        ):
            raise _ProtocolError("native Calendar source ledger start is invalid")
        frame["scheduled_source_ledger"] = {
            "caller": borrow.caller, "operation": borrow.operation, "input_bytes": body_input_bytes,
        }
    elif isinstance(borrow, NativeJobDispatchStatusRequest):
        if (
            borrow.operation not in ("read", "settle")
            or not 0 < body_input_bytes <= _JOB_DISPATCH_STATUS_INPUT_LIMIT
        ):
            raise _ProtocolError("native Broker status start is invalid")
        frame["job_dispatch_status"] = {
            "operation": borrow.operation, "input_bytes": body_input_bytes,
        }
    elif isinstance(borrow, NativeSavedCalculatorRequest):
        validation = isinstance(borrow, NativeSavedCalculatorValidationRequest)
        evaluation = isinstance(borrow, NativeSavedCalculatorEvaluationRequest)
        limit = _CALCULATOR_EXPRESSION_LIMIT if validation else _SAVED_CALCULATOR_INPUT_LIMIT
        if not 0 < body_input_bytes <= limit:
            raise _ProtocolError("native saved Calculator input size is invalid")
        if borrow.caller not in (
            "ordinary", "side-chat", "calendar", "calendar-manual", "calendar-status",
            "incoming-ordinary", "incoming-calendar", "incoming-calendar-manual",
        ) or (
            borrow.caller != "ordinary" and not (validation or evaluation)
        ):
            raise _ProtocolError("native saved Calculator caller is invalid")
        frame["saved_calculator"] = {"input_bytes": body_input_bytes}
        if borrow.caller != "ordinary":
            frame["saved_calculator"]["caller"] = borrow.caller
        if validation:
            frame["saved_calculator"]["phase"] = "validate"
        elif evaluation:
            frame["saved_calculator"]["phase"] = "evaluate"
    elif isinstance(borrow, NativeAiRoutingRequest):
        if not 0 < body_input_bytes <= _AI_ROUTING_LIMIT:
            raise _ProtocolError("native AI routing input size is invalid")
        frame["ai_route"] = {"role": borrow.role, "input_bytes": body_input_bytes}
        if borrow.stream_result:
            frame["ai_route"]["stream_result"] = True
        elif borrow.usage_cost:
            frame["ai_route"]["usage_cost"] = True
        elif borrow.tool_intents:
            frame["ai_route"]["tool_intents"] = True
        elif borrow.pipeline is not None:
            frame["ai_route"]["pipeline"] = borrow.pipeline
        elif borrow.gateway_result:
            frame["ai_route"]["gateway_result"] = True
        elif borrow.reviewer_quote_result:
            frame["ai_route"]["reviewer_quote_result"] = True
        elif borrow.reviewer_generate_result:
            frame["ai_route"]["reviewer_generate_result"] = True
        elif borrow.gateway_policy:
            frame["ai_route"]["gateway_policy"] = True
    elif isinstance(borrow, NativeSavedLocalChatRequest):
        frame["saved_local_chat"] = _saved_local_chat_start(borrow)
        if project_local_chat_response:
            frame["saved_local_chat"]["project_response"] = True
        if borrow.compile_request:
            frame["saved_local_chat"]["compile_request"] = True
        if borrow.compile_policy:
            if not borrow.compile_request or not project_local_chat_response:
                raise NativeSavedLocalChatFailure("invalid")
            frame["saved_local_chat"]["compile_policy"] = True
    elif isinstance(borrow, NativeSavedTurnSettlementRequest):
        frame["turn_settlement"] = _turn_settlement_payload(borrow)
    elif isinstance(borrow, NativeConversationConfirmationRequest):
        frame["conversation_confirmation"] = _conversation_confirmation_payload(borrow)
    elif isinstance(borrow, NativeModelResolveRequest):
        if (
            type(borrow.role) is not str
            or borrow.role not in ("quote-generate", "quote-stream", "generate", "stream")
            or not is_canonical_model_resolve_identifier(borrow.identifier)
        ):
            raise _ProtocolError("native Model Resolve inputs are invalid")
        frame["model_resolve"] = {"role": borrow.role, "identifier": borrow.identifier}
    elif (
        isinstance(borrow, NativeProviderPrepareBorrow)
        and borrow.public_request_digest is not None
    ):
        if borrow.frozen_plan is not None or not 0 < body_input_bytes <= _JSON_LIMIT:
            raise _ProtocolError("native public Provider preparation input is invalid")
        frame["provider_public_prepare"] = {"input_bytes": body_input_bytes}
    else:
        request = borrow.request
        frame["request"] = {
            "connection-name": request["connection_name"],
            "endpoint": request["endpoint"],
            "catalog-provider-id": request.get("catalog_provider_id"),
            "display-name": request.get("display_name"),
            "capabilities": request.get("capabilities"),
        }
        frozen_plan = borrow.frozen_plan
        if frozen_plan is not None:
            frame["apply"] = dict(frozen_plan)
    try:
        if isinstance(borrow, NativeConversationAppendRequest):
            return _encode_append_start(frame)
        payload = json.dumps(
            frame, ensure_ascii=False, separators=(",", ":"), allow_nan=False,
        )
        encoded = payload.encode("utf-8")
    except UnicodeEncodeError:
        raise _ProtocolError("native Provider request contains invalid UTF-8") from None
    except (TypeError, ValueError, RecursionError):
        raise _ProtocolError("native Registry request JSON is invalid") from None
    start_limit = (
        _UI_PREFERENCES_START_LIMIT
        if isinstance(borrow, NativeUiPreferencesRequest)
        else _JSON_LIMIT
    )
    if len(encoded) > start_limit:
        if isinstance(borrow, NativeUiPreferencesRequest):
            raise NativeUiPreferencesUnsupported(
                "native UI Preferences START exceeds its local IPC bound",
            )
        raise _ProtocolError("native Provider preparation request exceeds its bound")
    return encoded


def _saved_local_chat_start(borrow: NativeSavedLocalChatRequest) -> dict[str, Any]:
    if (
        type(borrow.role) is not str
        or borrow.role not in _SAVED_LOCAL_CHAT_ROLES
        or type(borrow.connection_id) is not str
        or type(borrow.endpoint) is not str
        or not _bounded_revision(borrow.record_revision, 1)
        or type(borrow.input) is not bytes
        or not borrow.input
        or type(borrow.compile_request) is not bool
        or type(borrow.compile_policy) is not bool
    ):
        raise NativeSavedLocalChatFailure("invalid")
    try:
        connection_size = len(borrow.connection_id.encode("utf-8"))
        endpoint_size = len(borrow.endpoint.encode("utf-8"))
    except UnicodeEncodeError:
        raise NativeSavedLocalChatFailure("invalid") from None
    if not 0 < connection_size <= 256 or not 0 < endpoint_size <= 2048:
        raise NativeSavedLocalChatFailure("invalid")
    if len(borrow.input) > SAVED_LOCAL_CHAT_MAX_INPUT_BYTES:
        raise NativeSavedLocalChatFailure("limit-exceeded")
    return {
        "role": borrow.role,
        "connection_id": borrow.connection_id,
        "record_revision": borrow.record_revision,
        "endpoint": borrow.endpoint,
        "input_bytes": len(borrow.input),
    }


def _saved_orchestration_input(borrow: NativeSavedOrchestrationRequest) -> bytes:
    invalid = "native Saved Orchestration input is invalid"
    if not isinstance(borrow.input, Mapping):
        raise _ProtocolError(invalid)
    step_input = dict(borrow.input)
    assembly = step_input.keys() == {"messages"}
    if assembly:
        messages = step_input["messages"]
        if (
            borrow.caller != "saved-turn"
            or borrow.calendar_source is not None
            or not isinstance(messages, Mapping)
            or messages.keys() != {"conversation", "system_prompt"}
        ):
            raise _ProtocolError(invalid)
    elif step_input.keys() not in ({"request"}, {"state", "outcome"}):
        raise _ProtocolError(invalid)
    try:
        encoded = canonical_json(step_input)
    except (ValueError, RecursionError):
        if assembly:
            raise NativeSavedOrchestrationFailure("invalid") from None
        raise _ProtocolError(invalid) from None
    if assembly and len(encoded) > _SAVED_MESSAGES_LIMIT:
        raise NativeSavedOrchestrationFailure("limit-exceeded")
    return encoded


def _saved_input_immutable_digest(request: Mapping[str, Any]) -> str:
    return canonical_digest({
        key: value for key, value in request.items()
        if key not in _SAVED_INPUT_PROJECTED_FIELDS
    })


def _saved_input_body(borrow: NativeSavedInputRequest) -> tuple[bytes, str, str | None]:
    try:
        source = validate_saved_conversation_input(borrow.source)
        source_request = source["request"]
        immutable_digest = _saved_input_immutable_digest(source_request)
        projection = None
        accepted_digest = None
        if borrow.accepted is not None:
            if not callable(borrow.mark_publication_possible):
                raise ValueError
            accepted = validate_saved_conversation_input(borrow.accepted)
            accepted_request = accepted["request"]
            if (
                "resolved_chat_references" in source_request
                or _saved_input_immutable_digest(accepted_request) != immutable_digest
            ):
                raise NativeSavedInputFailure("conflict")
            accepted_digest = canonical_digest(accepted)
            projection = {
                "accepted_digest": accepted_digest,
                "context": {
                    "kind": "tobkiri.saved.input-projection.v1",
                    "task_context": accepted_request.get("task_context"),
                    "resolved_chat_references": accepted_request.get(
                        "resolved_chat_references",
                    ),
                    "target_settings": {key: source_request[key] for key in (
                        "tool_selection",
                    ) if key in source_request},
                },
            }
        body = canonical_json({"source": source, "projection": projection})
        return body, immutable_digest, accepted_digest
    except (ValueError, RecursionError):
        raise _ProtocolError("native Saved Turn input is invalid") from None


def _check_lossless_json(value: Any) -> None:
    """Reject Python values that JSON would silently coerce."""
    if type(value) is dict:
        for key, member in value.items():
            if type(key) is not str:
                raise TypeError
            _check_lossless_json(member)
    elif type(value) is list:
        for member in value:
            _check_lossless_json(member)
    elif type(value) not in (str, int, float, bool, type(None)):
        raise TypeError


def _ai_routing_input(borrow: NativeAiRoutingRequest) -> bytes:
    if (
        type(borrow.role) is not str
        or borrow.role not in ("quote-generate", "quote-stream", "generate", "stream")
        or (borrow.stream_result and borrow.role != "stream")
        or (
            borrow.usage_cost
            and (borrow.stream_result or borrow.role not in ("generate", "stream"))
        )
        or (
            borrow.tool_intents
            and (
                borrow.stream_result or borrow.usage_cost
                or borrow.role not in ("generate", "stream")
            )
        )
        or (
            borrow.pipeline is not None
            and (
                type(borrow.pipeline) is not str
                or borrow.pipeline not in ("prepare", "failover")
                or borrow.stream_result or borrow.usage_cost or borrow.tool_intents
                or (borrow.pipeline == "failover" and borrow.role != "generate")
            )
        )
        or (
            borrow.gateway_result
            and (
                borrow.stream_result or borrow.usage_cost or borrow.tool_intents
                or borrow.pipeline is not None
            )
        )
        or (
            (borrow.reviewer_quote_result or borrow.reviewer_generate_result)
            and (
                borrow.role
                != ("quote-generate" if borrow.reviewer_quote_result else "generate")
                or borrow.stream_result or borrow.usage_cost or borrow.tool_intents
                or borrow.pipeline is not None
                or borrow.gateway_result or borrow.gateway_policy
                or (borrow.reviewer_quote_result and borrow.reviewer_generate_result)
            )
        )
        or (
            borrow.gateway_policy
            and (
                borrow.stream_result or borrow.usage_cost or borrow.tool_intents
                or borrow.pipeline is not None or borrow.gateway_result
            )
        )
        or not isinstance(borrow.input, Mapping)
        or (borrow.usage_cost and borrow.input.keys() != AI_USAGE_COST_INPUT_FIELDS)
        or (borrow.tool_intents and borrow.input.keys() != AI_TOOL_INTENTS_INPUT_FIELDS)
        or (
            borrow.pipeline == "prepare"
            and not AI_PIPELINE_PREPARE_REQUIRED_FIELDS <= borrow.input.keys()
        )
        or (
            borrow.pipeline == "failover"
            and borrow.input.keys() != AI_PIPELINE_FAILOVER_INPUT_FIELDS
        )
    ):
        raise NativeAiRoutingFailure("invalid")
    if borrow.gateway_policy:
        phase = borrow.input.get("phase")
        if (
            type(phase) is not str
            or borrow.input.keys() != _AI_GATEWAY_POLICY_INPUT_FIELDS.get(phase)
        ):
            raise NativeAiRoutingFailure("invalid")
    if borrow.reviewer_quote_result or (
        borrow.gateway_result and borrow.role in _AI_GATEWAY_QUOTE_ROLES
    ):
        quote = borrow.input.get("value")
        if (
            borrow.input.keys() != {"role", "value"}
            or borrow.input["role"] != borrow.role
            or type(quote) is not dict
            or quote.keys() != _AI_GATEWAY_QUOTE_IDENTITY_FIELDS | {"pricing"}
            or any(
                type(quote[field]) is not str for field in _AI_GATEWAY_QUOTE_IDENTITY_FIELDS
            )
            or type(quote["pricing"]) is not dict
            or quote["pricing"].keys() != _AI_GATEWAY_QUOTE_PRICING_FIELDS
        ):
            raise NativeAiRoutingFailure("invalid")
    elif borrow.gateway_result or borrow.reviewer_generate_result:
        fields = _AI_GATEWAY_RESULT_INPUT_FIELDS
        if borrow.role == "stream":
            fields |= _AI_GATEWAY_STREAM_RESULT_FIELDS
        candidate = borrow.input.get("candidate")
        if (
            borrow.input.keys() != fields
            or type(borrow.input["role"]) is not str
            or borrow.input["role"] != borrow.role
            or type(borrow.input["request_id"]) is not str
            or type(candidate) is not dict
            or candidate.keys() != _AI_GATEWAY_CANDIDATE_FIELDS
            or any(type(field) is not str for field in candidate.values())
        ):
            raise NativeAiRoutingFailure("invalid")
    if borrow.pipeline == "prepare":
        handle = borrow.input.get("credential_handle")
        if handle is not None and (
            type(handle) is not str or not handle.startswith(("credential:", "opaque:"))
        ):
            raise NativeProviderRegistryRequiresLegacyRead(
                "AI request prepare requires the signed credential handle check",
            )
    try:
        step_input = dict(borrow.input)
        if (
            borrow.pipeline is not None
            or borrow.gateway_result
            or borrow.reviewer_quote_result
            or borrow.reviewer_generate_result
            or borrow.gateway_policy
        ):
            _check_lossless_json(step_input)
        payload = json.dumps(
            step_input, ensure_ascii=False, separators=(",", ":"), allow_nan=False,
        ).encode("utf-8")
    except (TypeError, ValueError, RecursionError):
        raise NativeProviderRegistryRequiresLegacyRead(
            "AI routing input is outside the native JSON envelope",
        ) from None
    if len(payload) > _AI_ROUTING_LIMIT:
        raise NativeProviderRegistryRequiresLegacyRead(
            "AI routing input is outside the native byte limit",
        )
    return payload


def _encode_append_start(frame: dict[str, Any]) -> bytes:
    encoder = json.JSONEncoder(
        ensure_ascii=False, separators=(",", ":"), allow_nan=False,
    )
    encoded = bytearray()
    for part in encoder.iterencode(frame):
        remaining = _APPEND_START_LIMIT - len(encoded)
        # UTF-8 never uses fewer bytes than code points.
        if len(part) > remaining:
            break
        chunk = part.encode("utf-8")
        if len(chunk) > remaining:
            break
        encoded.extend(chunk)
    else:
        return bytes(encoded)
    raise NativeProviderRegistryRequiresLegacyRead(
        "native Conversation append exceeds its request bound",
    )


def _turn_settlement_payload(borrow: NativeSavedTurnSettlementRequest) -> dict[str, Any]:
    invalid = "native saved-turn settlement inputs are invalid"
    revision = borrow.expected_revision
    if (
        type(borrow.caller) is not str
        or borrow.caller not in _SAVED_TURN_ORIGINS
        or not isinstance(borrow.turn_id, str)
        or _TURN_IDENTIFIER.fullmatch(borrow.turn_id) is None
        or not isinstance(borrow.input_digest, str)
        or _TURN_INPUT_DIGEST.fullmatch(borrow.input_digest) is None
        or (borrow.caller in {"saved-reconcile", "side-chat-reconcile"} and revision is None)
        or (
            revision is not None and (type(revision) is not int or not 0 < revision <= _U64_MAX)
        )
        or not isinstance(borrow.result_reference, Mapping)
    ):
        raise _ProtocolError(invalid)
    try:
        reference = json.dumps(
            dict(borrow.result_reference), ensure_ascii=False, separators=(",", ":"),
            allow_nan=False,
        )
        reference_size = len(reference.encode("utf-8"))
    except (TypeError, ValueError, RecursionError):
        raise _ProtocolError(invalid) from None
    if reference_size > _TURN_REFERENCE_LIMIT:
        raise _ProtocolError("native saved-turn settlement reference exceeds its envelope")
    return {
        "caller": borrow.caller,
        "turn_id": borrow.turn_id,
        "input_digest": borrow.input_digest,
        "expected_revision": revision,
        "result_reference": reference,
    }


def _matches(pattern: re.Pattern[str], value: object) -> bool:
    return type(value) is str and pattern.fullmatch(value) is not None


def _bounded_revision(value: object, minimum: int) -> bool:
    return type(value) is int and minimum <= value <= _U64_MAX


def _turn_start_payload(borrow: NativeSavedTurnStartRequest) -> dict[str, Any]:
    key = borrow.calendar_source_key
    if (
        borrow.caller not in (
            "saved-turn", "side-chat", "calendar", "calendar-manual", "calendar-status",
        )
        or type(borrow.action) is not str
        or borrow.action not in ("begin", "claim")
        or not is_native_saved_turn_start_identifier(borrow.turn_id)
        or not is_native_saved_turn_start_identifier(borrow.conversation_id)
        or type(borrow.conversation_revision) is not int
        or not 1 <= borrow.conversation_revision <= MAX_SAFE_INTEGER
        or not _matches(_TURN_INPUT_DIGEST, borrow.input_digest)
        or not _matches(_TURN_INPUT_DIGEST, borrow.source_digest)
        or (key is not None and (
            borrow.caller not in _SCHEDULED_SOURCE_LEDGER_ROLE_MARKERS
            or not _matches(_CALENDAR_SOURCE_KEY, key)
        ))
    ):
        raise _ProtocolError("native saved Turn start inputs are invalid")
    return {
        **({"caller": borrow.caller} if borrow.caller != "saved-turn" else {}),
        "action": borrow.action,
        "turn_id": borrow.turn_id,
        "conversation_id": borrow.conversation_id,
        "conversation_revision": borrow.conversation_revision,
        "input_digest": borrow.input_digest,
        "source_digest": borrow.source_digest,
        **({"calendar_source_key": key} if key is not None else {}),
    }


def _turn_cancellation_payload(
    borrow: NativeSavedTurnCancellationRequest,
) -> dict[str, Any]:
    if (
        type(borrow.action) is not str
        or borrow.action not in ("request", "confirm")
        or not is_native_saved_turn_start_identifier(borrow.turn_id)
        or not callable(borrow.mark_publication_possible)
    ):
        raise _ProtocolError("native saved Turn cancellation inputs are invalid")
    return {"turn_id": borrow.turn_id, "action": borrow.action}


def _guidance_stop_payload(borrow: NativeGuidanceStopRequest) -> dict[str, Any]:
    expected = borrow.expected_active_turn_id
    if (
        not is_native_saved_turn_start_identifier(borrow.turn_id)
        or (
            expected is not None
            and not is_native_saved_turn_start_identifier(expected)
        )
        or not callable(borrow.mark_publication_possible)
    ):
        raise _ProtocolError("native guidance stop inputs are invalid")
    return {
        "turn_id": borrow.turn_id,
        "expected_active_turn_id": expected,
    }


def _conversation_append_payload(
    borrow: NativeConversationAppendRequest,
) -> dict[str, Any]:
    invalid = "native Conversation append inputs are invalid"
    request = borrow.request
    if not isinstance(request, Mapping) or set(request) != {
        "conversation_id", "expected_conversation_revision", "message", "saved_input",
    }:
        raise _ProtocolError(invalid)
    conversation_id = request["conversation_id"]
    revision = request["expected_conversation_revision"]
    message = request["message"]
    saved = request["saved_input"]
    if (
        borrow.caller not in ("saved-turn", "side-chat")
        or not _matches(_TURN_IDENTIFIER, conversation_id)
        or type(revision) is not int
        or revision < 1
        or not isinstance(message, Mapping)
        or not _matches(_SAVED_MESSAGE_ID, message.get("id"))
        or message.get("role") not in ("user", "assistant")
        or "content" not in message
        or not isinstance(saved, Mapping)
        or set(saved) != {"request"}
    ):
        raise _ProtocolError(invalid)
    initial = saved["request"]
    if (
        not isinstance(initial, Mapping)
        or initial.get("conversation_id") != conversation_id
        or not _matches(_TURN_IDENTIFIER, initial.get("turn_id"))
    ):
        raise _ProtocolError(invalid)
    if revision >= 1 << 63:
        raise NativeProviderRegistryRequiresLegacyRead(
            "native Conversation append revision exceeds its bound",
        )
    return {
        **({"caller": "side-chat"} if borrow.caller == "side-chat" else {}),
        "request": {
            "conversation_id": conversation_id,
            "expected_conversation_revision": revision,
            "message": dict(message),
            "saved_input": {"request": dict(initial)},
        },
    }


def _conversation_confirmation_payload(
    borrow: NativeConversationConfirmationRequest,
) -> dict[str, Any]:
    invalid = "native Conversation confirmation inputs are invalid"
    if (
        type(borrow.caller) is not str
        or borrow.caller not in _SAVED_TURN_ORIGINS
        or not isinstance(borrow.terminal, Mapping)
    ):
        raise _ProtocolError(invalid)
    terminal = dict(borrow.terminal)
    if (
        set(terminal) != {
            "id", "profile_id", "conversation_id", "request_id", "status", "revision",
            "conversation_revision", "input_digest", "result_reference",
        }
        or not _matches(_TURN_IDENTIFIER, terminal["id"])
        or terminal["profile_id"] != borrow.context.profile_id
        or not _matches(_TURN_IDENTIFIER, terminal["conversation_id"])
        or not _matches(_SAVED_TURN_REQUEST_ID, terminal["request_id"])
        or terminal["status"] != "completed"
        or not _bounded_revision(terminal["revision"], 3)
        or not _bounded_revision(terminal["conversation_revision"], 1)
        or not _matches(_TURN_INPUT_DIGEST, terminal["input_digest"])
        or not isinstance(terminal["result_reference"], Mapping)
    ):
        raise _ProtocolError(invalid)
    reference = dict(terminal["result_reference"])
    if (
        set(reference) != {
            "conversation_id", "conversation_revision", "user_message_id",
            "assistant_message_id", "outcome_digest",
        }
        or reference["conversation_id"] != terminal["conversation_id"]
        or not _bounded_revision(reference["conversation_revision"], 1)
        or reference["conversation_revision"] != terminal["conversation_revision"] + 2
        or not _matches(_SAVED_MESSAGE_ID, reference["user_message_id"])
        or not _matches(_SAVED_MESSAGE_ID, reference["assistant_message_id"])
        or not _matches(_TURN_INPUT_DIGEST, reference["outcome_digest"])
    ):
        raise _ProtocolError(invalid)
    terminal["result_reference"] = reference
    return {"caller": borrow.caller, "terminal": terminal}


def _decode_plan(payload: bytes, limit: int) -> dict[str, Any]:
    try:
        plan = strict_loads(payload, max_bytes=limit)
    except (ValueError, RecursionError):
        raise _ProtocolError("native Provider preparation plan is invalid") from None
    if not isinstance(plan, dict):
        raise _ProtocolError("native Provider preparation plan is invalid")
    return plan


def _decode_scheduled_source_ledger(
    payload: bytes, operation: ScheduledSourceLedgerOperation,
) -> dict[str, Any]:
    plan = _decode_plan(payload, _SCHEDULED_SOURCE_LEDGER_REPLY_LIMIT)
    if plan.keys() != {"value"} or canonical_json(plan) != payload:
        raise _ProtocolError("native Calendar source ledger reply is invalid")
    value = plan["value"]
    expected = {
        "admit": (dict, type(None)),
        "recover-source": (dict, type(None)),
        "bind-source": (dict,),
        "has-source": (bool,),
        "bind-destination": (str,),
        "finish": (dict,),
    }
    if type(value) not in expected[operation]:
        raise _ProtocolError("native Calendar source ledger result has the wrong type")
    return plan


def _job_dispatch_status_bytes(value: object, limit: int) -> bytes:
    invalid = "native Broker status base64 is invalid"
    if type(value) is not str or len(value) > 4 * ((limit + 2) // 3):
        raise _ProtocolError(invalid)
    try:
        decoded = base64.b64decode(value, validate=True)
    except (ValueError, binascii.Error):
        raise _ProtocolError(invalid) from None
    if len(decoded) > limit or base64.b64encode(decoded).decode("ascii") != value:
        raise _ProtocolError(invalid)
    return decoded


def _job_dispatch_status_input(borrow: NativeJobDispatchStatusRequest) -> bytes:
    invalid = "native Broker status input is invalid"
    expected = {"key"} if borrow.operation == "read" else {
        "key", "observed", "status", "result",
    }
    if (
        borrow.operation not in ("read", "settle")
        or not isinstance(borrow.input, Mapping)
        or borrow.input.keys() != expected
        or (
            borrow.operation == "settle"
            and not callable(borrow.mark_publication_possible)
        )
        or (
            borrow.operation == "read"
            and borrow.mark_publication_possible is not None
        )
    ):
        raise _ProtocolError(invalid)
    value = dict(borrow.input)
    if not _matches(_TURN_IDENTIFIER, value["key"]):
        raise _ProtocolError(invalid)
    if borrow.operation == "settle":
        if (
            type(value["status"]) is not str
            or value["status"] not in _JOB_DISPATCH_STATUSES
        ):
            raise _ProtocolError(invalid)
        _job_dispatch_status_bytes(value["observed"], _JOB_DISPATCH_STATUS_ROW_LIMIT)
        _job_dispatch_status_bytes(value["result"], _JOB_DISPATCH_STATUS_RESULT_LIMIT)
    try:
        body = canonical_json(value)
    except (ValueError, RecursionError):
        raise _ProtocolError(invalid) from None
    if len(body) > _JOB_DISPATCH_STATUS_INPUT_LIMIT:
        raise _ProtocolError("native Broker status input exceeds IPC limit")
    return body


def _decode_job_dispatch_status(
    payload: bytes, operation: JobDispatchStatusOperation, *,
    publication_possible: bool,
) -> bytes | None | NativeJobDispatchStatusFinal:
    invalid = "native Broker status reply is invalid"
    reply = _decode_plan(payload, _JOB_DISPATCH_STATUS_REPLY_LIMIT)
    if canonical_json(reply) != payload:
        raise _ProtocolError(invalid)
    if reply.keys() == {"final"}:
        if operation != "read":
            raise _ProtocolError(invalid)
        row = _job_dispatch_status_bytes(reply["final"], _JOB_DISPATCH_STATUS_ROW_LIMIT)
        if not row:
            raise _ProtocolError(invalid)
        return NativeJobDispatchStatusFinal(row)
    if reply.keys() != {"row"}:
        raise _ProtocolError(invalid)
    if operation == "settle" and (
        not publication_possible or reply["row"] is None
    ):
        raise _ProtocolError("native Broker status settlement proof is missing")
    if reply["row"] is None:
        return None
    return _job_dispatch_status_bytes(reply["row"], _JOB_DISPATCH_STATUS_ROW_LIMIT)


def _saved_calculator_input(borrow: NativeSavedCalculatorRequest) -> bytes:
    """Encode the bounded retained operation using the original float-safe ABI."""
    value = borrow.input
    if (
        not isinstance(value, Mapping)
        or value.keys()
        != {
            "approval_capture_digest",
            "approval_request_digest",
            "approval_request_id",
            "approval_scope",
            "operation",
            "selection_id",
        }
        or not _matches(_TURN_INPUT_DIGEST, value.get("approval_capture_digest"))
        or not _matches(_TURN_INPUT_DIGEST, value.get("approval_request_digest"))
        or type(value.get("approval_request_id")) is not str
        or not value["approval_request_id"]
        or len(value["approval_request_id"]) > 256
        or type(value.get("selection_id")) is not str
        or re.fullmatch(
            r"action-approval-policy-selection-v1-[0-9a-f]{64}",
            value["selection_id"],
        ) is None
        or not isinstance(value.get("approval_scope"), Mapping)
        or not isinstance(value.get("operation"), Mapping)
        or value["operation"].keys()
        != {
            "prepared_snapshot",
            "context",
            "scope",
            "contract",
            "operation",
            "operation_class",
            "workspace_root",
        }
        or any(
            not isinstance(value["operation"].get(key), Mapping)
            for key in ("prepared_snapshot", "context", "scope")
        )
        or any(
            type(value["operation"].get(key)) is not str
            or not value["operation"][key]
            for key in ("contract", "operation", "operation_class", "workspace_root")
        )
        or not callable(borrow.assert_current)
        or not callable(getattr(borrow.cancellation_requested, "is_set", None))
    ):
        raise NativeSavedCalculatorFailure("invalid")
    try:
        encoded = json.dumps(
            dict(value), ensure_ascii=False, allow_nan=False,
            separators=(",", ":"), sort_keys=True,
        ).encode("utf-8", errors="strict")
    except (TypeError, ValueError, UnicodeError, RecursionError):
        raise NativeSavedCalculatorFailure("invalid") from None
    if not encoded or len(encoded) > _SAVED_CALCULATOR_INPUT_LIMIT:
        raise NativeSavedCalculatorFailure("limit-exceeded")
    return encoded


def _decode_saved_calculator_result(payload: bytes) -> NativeSavedCalculatorResult:
    invalid = "native saved Calculator receipt is invalid"
    try:
        result = _decode_plan(payload, _SAVED_CALCULATOR_REPLY_LIMIT)
        if result.keys() != {"grant_id", "operation_capture_digest", "scope"}:
            raise ValueError
        if canonical_json(result) != payload:
            raise ValueError
        if (
            type(result["grant_id"]) is not str
            or _SAVED_CALCULATOR_GRANT_ID.fullmatch(result["grant_id"]) is None
            or not _matches(_TURN_INPUT_DIGEST, result["operation_capture_digest"])
            or not isinstance(result["scope"], dict)
        ):
            raise ValueError
        return NativeSavedCalculatorResult(
            result["grant_id"],
            result["operation_capture_digest"],
            result["scope"],
        )
    except (ValueError, RecursionError, _ProtocolError):
        raise _ProtocolError(invalid) from None


def _decode_saved_input(
    payload: bytes, immutable_digest: str, *,
    proposed_digest: str | None, publication_possible: bool,
) -> dict[str, Any]:
    try:
        result = _decode_plan(payload, MAX_CANONICAL_JSON_BYTES)
        if result.keys() != {"accepted"} or canonical_json(result) != payload:
            raise ValueError
        if result["accepted"] is None and proposed_digest is None:
            return result
        accepted = validate_saved_conversation_input(result["accepted"])
        if _saved_input_immutable_digest(accepted["request"]) != immutable_digest:
            raise ValueError
        if publication_possible and canonical_digest(accepted) != proposed_digest:
            raise ValueError
        return result
    except (ValueError, RecursionError, _ProtocolError):
        raise _ProtocolError("native Saved Turn input result is invalid") from None


def _decode_owner_result(payload: bytes, invalid: str) -> Any:
    # The guest's opaque owner result uses Python JSON, including integers
    # outside the strict-canonical range. The frame already bounds its bytes.

    def unique_object(pairs: list[tuple[str, Any]]) -> dict[str, Any]:
        result = dict(pairs)
        if len(result) != len(pairs):
            raise ValueError
        return result

    def integer(token: str) -> int:
        if len(token.removeprefix("-")) > _OWNER_MAX_INTEGER_DIGITS:
            raise ValueError
        return int(token)

    def finite_float(token: str) -> float:
        number = float(token)
        if not math.isfinite(number):
            raise ValueError
        return number

    try:
        return json.loads(
            payload.decode("utf-8"), object_pairs_hook=unique_object,
            parse_int=integer, parse_float=finite_float, parse_constant=finite_float,
        )
    except (ValueError, RecursionError):
        raise _ProtocolError(invalid) from None


def _decode_provider_model_access_publication(
    payload: bytes, borrow: NativeProviderModelAccessPublicationRequest,
) -> dict[str, Any]:
    invalid = "native Model Access owner result is invalid"
    result = _decode_owner_result(payload, invalid)
    if (
        type(result) is not dict
        or result.keys() != {
            "provider_instance_id", "profile_id", "model_access", "store_revision",
        }
        or result["provider_instance_id"] != borrow.provider_instance_id
        or result["profile_id"] != borrow.context.profile_id
        or type(result["model_access"]) is not dict
        or type(result["store_revision"]) not in (int, float)
    ):
        raise _ProtocolError(invalid)
    return result


def _decode_ui_settings_view_result(
    payload: bytes, role: str,
) -> dict[str, Any]:
    """Accept only one of the two established public Settings response shapes."""

    invalid = "native UI Settings view result is invalid"
    result = _decode_owner_result(payload, invalid)

    def valid_settings(value: object) -> bool:
        return (
            type(value) is dict
            and value.keys() == {"sections", "values", "document_revision"}
            and type(value["sections"]) is list
            and type(value["values"]) is dict
            and type(value["document_revision"]) is int
            and value["document_revision"] >= 0
        )

    if role in ("settings", "reviewer-settings"):
        valid = valid_settings(result)
    elif role == "full-catalog":
        valid = (
            type(result) is dict
            and result.keys() == {
                "app", "shell", "parts", "component_bindings", "sidebar",
                "settings", "chat_rendering", "extension_points",
            }
            and type(result["app"]) is dict
            and type(result["shell"]) is dict
            and type(result["parts"]) is list
            and type(result["component_bindings"]) is list
            and type(result["sidebar"]) is dict
            and result["sidebar"].keys() == {"filters", "items"}
            and type(result["sidebar"]["filters"]) is list
            and type(result["sidebar"]["items"]) is list
            and valid_settings(result["settings"])
            and type(result["chat_rendering"]) is dict
            and result["chat_rendering"].keys() == {"renderers"}
            and type(result["chat_rendering"]["renderers"]) is list
            and type(result["extension_points"]) is list
        )
    else:
        valid = False
    if not valid or type(result) is not dict:
        raise _ProtocolError(invalid)
    return result


def _decode_ui_preferences_result(
    payload: bytes, request: Mapping[str, Any],
) -> dict[str, Any]:
    """Require the owner receipt to echo only the submitted diff and next revision."""

    invalid = "native UI Preferences owner result is invalid"
    if (
        request.keys() != {"changes", "expected_revision"}
        or not isinstance(request.get("changes"), Mapping)
        or type(request.get("expected_revision")) is not int
    ):
        raise _ProtocolError(invalid)
    result = _decode_owner_result(payload, invalid)
    changes = dict(request["changes"])
    try:
        values_match = (
            type(result) is dict
            and type(result.get("values")) is dict
            and canonical_json(result["values"]) == canonical_json(changes)
        )
    except (TypeError, ValueError, RecursionError):
        values_match = False
    expected_revision = request["expected_revision"]
    if (
        type(result) is not dict
        or result.keys() != {"values", "document_revision"}
        or not values_match
        or type(result["document_revision"]) is not int
        or result["document_revision"] != expected_revision + 1
    ):
        raise _ProtocolError(invalid)
    return result


def _decode_projected_local_chat(
    payload: bytes, role: SavedLocalChatRole,
) -> dict[str, Any]:
    invalid = "native saved local chat projection is invalid"
    result = _decode_owner_result(payload, invalid)
    keys = {"output", "tool_intents", "usage", "finish_reason"}
    stream = role in ("stream", "side-chat-stream")
    if stream:
        keys.add("events")
    if (
        type(result) is not dict
        or set(result) != keys
        or type(result["tool_intents"]) is not list
        or type(result["usage"]) is not dict
        or (stream and type(result["events"]) is not list)
    ):
        raise _ProtocolError(invalid)
    return result


def _decode_ai_routing(payload: bytes) -> dict[str, Any]:
    invalid = "native AI routing result is invalid"
    result = _decode_owner_result(payload, invalid)
    if (
        type(result) is not dict
        or set(result) != {"selected", "candidates", "excluded", "deterministic"}
        or result["deterministic"] is not True
        or type(result["candidates"]) is not list
        or type(result["excluded"]) is not list
        or any(type(item) is not dict for item in result["candidates"])
        or any(type(item) is not dict for item in result["excluded"])
        or result["selected"] != next(iter(result["candidates"]), None)
    ):
        raise _ProtocolError(invalid)
    return result


def _decode_ai_pipeline_prepare(
    payload: bytes, borrow: NativeAiRoutingRequest,
) -> dict[str, Any]:
    invalid = "native AI request prepare result is invalid"
    result = _decode_owner_result(payload, invalid)
    if (
        type(result) is not dict
        or result.keys() != _AI_PIPELINE_PREPARE_RESULT_FIELDS
        or type(result["request_id"]) is not str
        or not result["request_id"]
        or result["request_id"] != str(borrow.input["request_id"]).strip()
        or type(result["decision_time"]) not in (int, float)
        or type(result["deadline"]) not in (int, float)
        or result["deadline"] <= result["decision_time"]
        or type(result["messages"]) is not list
        or type(result["parameters"]) is not dict
        or type(result["tools"]) is not list
        or type(result["requirements"]) is not dict
        or result["allow_failover"] is not bool(borrow.input.get("allow_failover"))
        or type(result["policy_revision"]) is not str
    ):
        raise _ProtocolError(invalid)
    handle = result["credential_handle"]
    if handle != borrow.input.get("credential_handle") or (
        handle is not None
        and (type(handle) is not str or not handle.startswith(("credential:", "opaque:")))
    ):
        raise _ProtocolError(invalid)
    return result


def _decode_ai_pipeline_failover(payload: bytes) -> dict[str, Any]:
    invalid = "native AI failover result is invalid"
    result = _decode_owner_result(payload, invalid)
    if (
        type(result) is not dict
        or result.keys() != {"allowed", "checks", "reason"}
        or type(result["checks"]) is not dict
        or result["checks"].keys() != set(_AI_PIPELINE_FAILOVER_CHECKS)
        or any(type(value) is not bool for value in result["checks"].values())
    ):
        raise _ProtocolError(invalid)
    reason = next(
        (key for key in _AI_PIPELINE_FAILOVER_CHECKS if not result["checks"][key]),
        "replay_safe_failover",
    )
    if result["reason"] != reason or result["allowed"] is not (
        reason == "replay_safe_failover"
    ):
        raise _ProtocolError(invalid)
    return result


def _decode_ai_gateway_result(
    payload: bytes, borrow: NativeAiRoutingRequest,
) -> dict[str, Any]:
    invalid = "native AI Gateway result is invalid"
    result = _decode_owner_result(payload, invalid)
    if borrow.role in _AI_GATEWAY_QUOTE_ROLES:
        fields = _AI_GATEWAY_QUOTE_IDENTITY_FIELDS | {"pricing"}
        if (
            type(result) is not dict
            or result.keys() != fields | {"route_binding"}
            or any(
                result[field] != borrow.input["value"][field]
                for field in _AI_GATEWAY_QUOTE_IDENTITY_FIELDS
            )
            or result["route_binding"] != {field: result[field] for field in fields}
        ):
            raise _ProtocolError(invalid)
        pricing = result["pricing"]
        if (
            type(pricing) is not dict
            or pricing.keys() != _AI_GATEWAY_QUOTE_PRICING_FIELDS | {"unit"}
            or pricing["unit"] != "usd_per_token"
            or type(pricing["currency"]) is not str
            or not 0 < len(pricing["currency"]) <= 16
            or any(
                rate is not None and (type(rate) is not str or not 0 < len(rate) <= 128)
                for rate in (pricing["input"], pricing["output"])
            )
        ):
            raise _ProtocolError(invalid)
        return result
    fields = {
        "status", "request_id", "model_id", "provider_instance_id", "output",
        "tool_intents", "finish_reason",
    }
    if borrow.role == "stream":
        fields.update({"delivery_mode", "events", "attempts"})
        valid_fields = type(result) is dict and result.keys() == fields
    else:
        fields.update({
            "catalog_provider_instance_id", "catalog_revision", "pricing_revision",
            "usage", "usage_provenance",
        })
        valid_fields = type(result) is dict and (
            result.keys() in (fields, fields | {"task_state"})
        )
    candidate = borrow.input["candidate"]
    if (
        not valid_fields
        or result["status"] != "ok"
        or result["request_id"] != borrow.input["request_id"]
        or result["model_id"] != candidate["model_id"]
        or result["provider_instance_id"] != candidate["provider_instance_id"]
        or type(result["tool_intents"]) is not list
    ):
        raise _ProtocolError(invalid)
    if borrow.role == "stream":
        if type(result["events"]) is not list or type(result["attempts"]) is not list:
            raise _ProtocolError(invalid)
    elif (
        result["catalog_provider_instance_id"]
        != candidate["catalog_provider_instance_id"]
        or result["catalog_revision"] != candidate["catalog_revision"]
        or result["pricing_revision"] != candidate["catalog_revision"]
        or type(result["usage"]) is not dict
        or type(result["usage_provenance"]) is not str
        or type(result["finish_reason"]) is not str
        or ("task_state" in result and type(result["task_state"]) is not str)
    ):
        raise _ProtocolError(invalid)
    return result


def _decode_ai_gateway_policy(
    payload: bytes, borrow: NativeAiRoutingRequest,
) -> dict[str, Any]:
    invalid = "native AI Gateway policy result is invalid"
    result = _decode_owner_result(payload, invalid)
    if type(result) is not dict:
        raise _ProtocolError(invalid)
    if borrow.input["phase"] == "model-profile":
        if (
            result.keys() != {"model_profile_id", "requirements", "parameters"}
            or type(result["model_profile_id"]) is not str
            or type(result["requirements"]) is not dict
            or type(result["parameters"]) is not dict
        ):
            raise _ProtocolError(invalid)
        return result

    if (
        result.keys() != _AI_GATEWAY_REQUIREMENT_RESULT_FIELDS
        or any(
            type(result[field]) is not list
            or any(type(item) is not str for item in result[field])
            or result[field] != sorted(set(result[field]))
            for field in _AI_GATEWAY_REQUIREMENT_LIST_FIELDS
        )
        or any(
            type(result[field]) is not bool
            for field in _AI_GATEWAY_REQUIREMENT_BOOL_FIELDS
        )
        or any(
            result[field] is not None and type(result[field]) is not str
            for field in _AI_GATEWAY_REQUIREMENT_OPTIONAL_STR_FIELDS
        )
        or type(result["minimum_context"]) is not int
        or result["minimum_context"] < 0
        or type(result["request_surface"]) is not str
        or (
            result["maximum_cost"] is not None
            and type(result["maximum_cost"]) is not float
        )
        or type(result["health_max_age"]) is not float
        or result["health_max_age"] < 0
    ):
        raise _ProtocolError(invalid)
    return result


def _decode_ai_stream_result(
    payload: bytes, borrow: NativeAiRoutingRequest,
) -> dict[str, Any]:
    invalid = "native AI stream normalization result is invalid"
    result = _decode_owner_result(payload, invalid)
    if type(result) is not dict or set(result) != {"events"}:
        raise _ProtocolError(invalid)
    events = result["events"]
    if type(events) is not list or not events:
        raise _ProtocolError(invalid)
    request_id = borrow.input.get("request_id")
    provider_attempt = borrow.input.get("provider_attempt")
    if not isinstance(request_id, str) or type(provider_attempt) is not int:
        raise _ProtocolError(invalid)
    request_id = request_id.strip()
    terminal_types = {"finish", "error"}
    event_types = terminal_types | {
        "text_delta", "thinking_delta", "tool_intent_delta", "usage",
    }
    event_keys = {
        "request_id", "sequence", "type", "delta", "tool_intent", "usage",
        "finish_reason", "error_code", "provider_attempt",
    }
    for sequence, event in enumerate(events):
        if (
            type(event) is not dict
            or set(event) != event_keys
            or event["request_id"] != request_id
            or type(event["provider_attempt"]) is not int
            or event["provider_attempt"] != provider_attempt
            or type(event["sequence"]) is not int
            or event["sequence"] != sequence
            or type(event["type"]) is not str
            or event["type"] not in event_types
            or (event["type"] in terminal_types) != (sequence == len(events) - 1)
        ):
            raise _ProtocolError(invalid)
    return result


def _decode_ai_usage_cost(payload: bytes) -> dict[str, Any]:
    invalid = "native AI Usage Cost result is invalid"
    result = _decode_owner_result(payload, invalid)
    numeric_fields = {"input_tokens", "output_tokens", "total_tokens", "cost"}
    if (
        type(result) is not dict
        or result.keys() != numeric_fields | {
            "currency", "known", "usage_provenance", "pricing_revision",
        }
        or type(result["known"]) is not bool
        or type(result["usage_provenance"]) is not str
    ):
        raise _ProtocolError(invalid)
    for field in numeric_fields:
        value = result[field]
        if value is not None and (
            type(value) not in (float, int) or not 0 <= value <= sys.float_info.max
        ):
            raise _ProtocolError(invalid)
    has_tokens = result["input_tokens"] is not None and result["output_tokens"] is not None
    if (result["total_tokens"] is not None) != has_tokens:
        raise _ProtocolError(invalid)
    if result["known"]:
        if not has_tokens or result["cost"] is None or type(result["currency"]) is not str:
            raise _ProtocolError(invalid)
    elif result["cost"] is not None or result["currency"] is not None:
        raise _ProtocolError(invalid)
    return result


def _decode_ai_tool_intents(
    payload: bytes, borrow: NativeAiRoutingRequest,
) -> dict[str, Any]:
    invalid = "native AI tool intent normalization result is invalid"
    result = _decode_owner_result(payload, invalid)
    values = borrow.input["intents"]
    count = len(values) if isinstance(values, list) else 0
    if (
        type(result) is not dict
        or result.keys() != {"intents"}
        or type(result["intents"]) is not list
        or len(result["intents"]) != count
    ):
        raise _ProtocolError(invalid)
    request_id = str(borrow.input["request_id"] or "").strip()
    fields = {
        "intent_id", "request_id", "operation", "arguments",
        "authority_granted", "approved", "approval_status", "executes",
    }
    for intent in result["intents"]:
        if (
            type(intent) is not dict
            or intent.keys() != fields
            or type(intent["intent_id"]) is not str
            or intent["request_id"] != request_id
            or type(intent["operation"]) is not str
            or type(intent["arguments"]) is not dict
            or intent["authority_granted"] is not False
            or intent["approved"] is not False
            or intent["approval_status"] != "unrequested"
            or intent["executes"] is not False
        ):
            raise _ProtocolError(invalid)
    return result


_PROJECTED_PROVIDER_REQUIRED = frozenset({
    "provider_instance_id", "display_name", "enabled", "credential_status",
    "health_status", "reachability", "observed_at",
})
_PROJECTED_PROVIDER_OPTIONAL = frozenset({"adapter_id", "catalog_provider_id"})


def _is_projected_provider(record: Any) -> bool:
    if (
        type(record) is not dict
        or not _PROJECTED_PROVIDER_REQUIRED <= record.keys()
        or record.keys() - _PROJECTED_PROVIDER_REQUIRED - _PROJECTED_PROVIDER_OPTIONAL
    ):
        return False
    observed_at = record["observed_at"]
    return (
        all(
            type(record[key]) is str and bool(record[key])
            for key in {"provider_instance_id", "display_name"}
            | (_PROJECTED_PROVIDER_OPTIONAL & record.keys())
        )
        and type(record["enabled"]) is bool
        and record["credential_status"] in ("not_required", "configured", "missing")
        and record["health_status"] in ("verified", "unverified")
        and record["reachability"] in ("available", "unavailable", "unknown")
        and (observed_at is None
             or type(observed_at) is int and 0 <= observed_at <= MAX_SAFE_INTEGER)
    )


def _decode_provider_snapshot(
    payload: bytes, profile_id: str, role: ProviderSnapshotRole,
) -> dict[str, Any]:
    invalid = "native Provider snapshot result is invalid"
    result = _decode_owner_result(payload, invalid)
    if role in _PROVIDER_HEALTH_ROLES:
        if (
            type(result) is not dict or result.keys() != {"providers"}
            or type(result["providers"]) is not list
            or not all(_is_provider_health(record) for record in result["providers"])
        ):
            raise _ProtocolError(invalid)
        return result
    if role in _PROJECTED_PROVIDER_SNAPSHOT_ROLES:
        if (
            type(result) is not dict or result.keys() != {"revision", "providers"}
            or type(result["revision"]) is not int or result["revision"] < 0
            or type(result["providers"]) is not list
            or not all(_is_projected_provider(record) for record in result["providers"])
        ):
            raise _ProtocolError(invalid)
        return result
    if not _is_raw_provider_snapshot(result, profile_id):
        raise _ProtocolError(invalid)
    return result


def _is_raw_provider_snapshot(result: Any, profile_id: str) -> bool:
    return (
        type(result) is dict
        and result.keys() == {"version", "profile_id", "revision", "providers"}
        and result["version"] == "rumi.provider-registry.store.v1"
        and result["profile_id"] == profile_id
        and type(result["providers"]) is list
        and all(type(record) is dict for record in result["providers"])
    )


def _is_provider_health(record: Any) -> bool:
    return (
        type(record) is dict
        and record.keys() == {"provider_instance_id", "status", "observed_at", "verified"}
        and type(record["provider_instance_id"]) is str
        and bool(record["provider_instance_id"])
        and type(record["verified"]) is bool
        and (
            record["status"] == "unknown"
            or record["verified"] and record["status"] in ("available", "unavailable")
        )
        and (
            record["observed_at"] is None
            or record["verified"] and type(record["observed_at"]) in (float, int)
        )
    )


def _model_access_projection_input(request: Mapping[str, Any]) -> bytes:
    """Cap the private projection before connecting, including large catalog replies."""
    result = bytearray()
    encoder = json.JSONEncoder(ensure_ascii=False, separators=(",", ":"), allow_nan=False)
    try:
        for part in encoder.iterencode(dict(request)):
            if len(part) > _OWNER_RESULT_LIMIT - len(result):
                break
            encoded = part.encode("utf-8")
            if len(encoded) > _OWNER_RESULT_LIMIT - len(result):
                break
            result.extend(encoded)
        else:
            return bytes(result)
    except (TypeError, ValueError, UnicodeError, RecursionError) as error:
        raise NativeProviderRegistryRequiresLegacyRead(
            "native Model Access input is outside the projection codec",
        ) from error
    raise NativeProviderRegistryRequiresLegacyRead(
        "native Model Access input exceeds the projection envelope",
    )


def _model_access_catalog_pages(
    request: Mapping[str, Any],
) -> Iterator[Mapping[str, Any]]:
    """Carry just the fields read by the existing catalog projection."""
    catalog = request["catalog"]
    if not isinstance(catalog, Mapping) or not isinstance(catalog.get("models"), list):
        raise ValueError("model catalog result is invalid")
    fixed = {
        key: catalog[key]
        for key in ("success", "ok", "is_error", "status", "inventory", "providers")
        if key in catalog
    }
    inventory = fixed.get("inventory")
    if isinstance(inventory, Mapping):
        fixed["inventory"] = {
            provider: {key: entry[key] for key in ("source", "stale") if key in entry}
            for provider, entry in inventory.items()
            if isinstance(entry, Mapping)
        }
    providers = fixed.get("providers")
    if isinstance(providers, list):
        fixed["providers"] = [
            {"provider_id": provider["provider_id"]}
            for provider in providers
            if isinstance(provider, Mapping) and "provider_id" in provider
        ]
    envelope = {**request, "catalog": {**fixed, "models": []}}
    overhead = len(_model_access_projection_input(envelope))
    page_bytes = overhead
    models = []
    for row in catalog["models"]:
        if not isinstance(row, Mapping):
            continue
        model = {
            key: row[key]
            for key in ("provider_id", "provider_model_id", "display_name")
            if key in row
        }
        size = len(_model_access_projection_input(model))
        if overhead + size > _OWNER_RESULT_LIMIT:
            raise NativeProviderRegistryRequiresLegacyRead(
                "native Model Access model exceeds the projection envelope",
            )
        if models and page_bytes + size + 1 > _MODEL_ACCESS_CATALOG_PAGE_BYTES:
            yield {**envelope, "catalog": {**fixed, "models": models}}
            models = []
            page_bytes = overhead
        page_bytes += size + bool(models)
        models.append(model)
    yield {**envelope, "catalog": {**fixed, "models": models}}


def project_model_access_catalog_pages(
    request: Mapping[str, Any],
    project: Callable[[Mapping[str, Any]], Mapping[str, Any] | None],
) -> dict[str, Any] | None:
    """Merge ordered Wasm results after checking each fresh Registry observation."""
    snapshot = None
    header = None
    models = []
    try:
        for page in _model_access_catalog_pages(request):
            projected = project(page)
            if projected is None:
                return None
            result = projected["result"]
            current_header = {
                key: value for key, value in result.items() if key != "models"
            }
            if snapshot is None:
                snapshot = projected["snapshot"]
                header = current_header
            elif snapshot != projected["snapshot"] or header != current_header:
                raise PermissionError(
                    "provider registry changed during catalog projection",
                )
            models.extend(result["models"])
    except NativeProviderRegistryRequiresLegacyRead:
        return None
    assert header is not None
    return {"snapshot": snapshot, "result": {**header, "models": models}}


def _decode_model_access_projection(
    payload: bytes, profile_id: str, request: Mapping[str, Any],
) -> dict[str, Any]:
    invalid = "native Model Access projection result is invalid"
    reply = _decode_owner_result(payload, invalid)
    if type(reply) is not dict:
        raise _ProtocolError(invalid)
    phase = request["phase"]
    if phase == "policy":
        result = reply
        if result.keys() != {
            "profile_id", "provider_instance_id", "registry_revision", "model_access",
            "native_capability",
        }:
            raise _ProtocolError(invalid)
        policy = result["model_access"]
        if policy is not None and (
            type(policy) is not dict
            or not {"version", "mode", "model_ids"} <= policy.keys() <= {
                "version", "mode", "model_ids", "native_filters",
            }
            or policy["version"] != "tobkiri.connection-model-access.v1"
            or policy["mode"] not in ("all", "explicit")
            or type(policy["model_ids"]) is not list
            or any(type(identifier) is not str for identifier in policy["model_ids"])
            or ("native_filters" in policy and type(policy["native_filters"]) is not dict)
        ):
            raise _ProtocolError(invalid)
        if result["native_capability"] is not None and type(result["native_capability"]) is not str:
            raise _ProtocolError(invalid)
    else:
        if (
            reply.keys() != {"result", "snapshot"}
            or not _is_raw_provider_snapshot(reply["snapshot"], profile_id)
            or type(reply["result"]) is not dict
        ):
            raise _ProtocolError(invalid)
        result = reply["result"]
        if phase == "prepare-catalog":
            if (
                not {"provider_id"} <= result.keys() <= {"provider_id", "discovery_filters"}
                or type(result["provider_id"]) is not str or not result["provider_id"]
                or ("discovery_filters" in result and type(result["discovery_filters"]) is not dict)
            ):
                raise _ProtocolError(invalid)
            return reply
        if (
            result.keys() != {"profile_id", "provider_instance_id", "models", "status"}
            or result["status"] not in ("live", "unavailable")
            or type(result["models"]) is not list
            or any(
                type(model) is not dict or model.keys() != {"model_id", "display_name"}
                or any(type(value) is not str for value in model.values())
                for model in result["models"]
            )
        ):
            raise _ProtocolError(invalid)
    if (
        result["profile_id"] != profile_id
        or result["provider_instance_id"] != request["provider_instance_id"]
    ):
        raise _ProtocolError(invalid)
    return reply


def _validate_conversation_list_owner(
    result: Any, profile_id: str, invalid: str,
) -> None:
    if (
        type(result) is not dict
        or result.keys() != {
            "version", "profile_id", "revision", "conversations", "migration",
        }
        or result["version"] != "rumi.conversation-store.v1"
        or result["profile_id"] != profile_id
        or type(result["conversations"]) is not list
    ):
        raise _ProtocolError(invalid)
    # Preserve the raw owner's existing deferred revision and row validation.


def _same_json_value(left: Any, right: Any) -> bool:
    """Compare decoded JSON values without Python's bool/int equivalence."""
    pending = [(left, right)]
    while pending:
        left_value, right_value = pending.pop()
        if type(left_value) is not type(right_value):
            return False
        if type(left_value) is dict:
            if left_value.keys() != right_value.keys():
                return False
            pending.extend(
                (left_value[key], right_value[key]) for key in left_value
            )
        elif type(left_value) is list:
            if len(left_value) != len(right_value):
                return False
            pending.extend(zip(left_value, right_value))
        elif type(left_value) is float:
            if (
                left_value != right_value
                or math.copysign(1.0, left_value) != math.copysign(1.0, right_value)
            ):
                return False
        elif left_value != right_value:
            return False
    return True


def _validate_conversation_get_owner(owner: Any, invalid: str) -> None:
    if (
        type(owner) is not dict
        or owner.keys() != {"conversation"}
        or type(owner["conversation"]) is not dict
    ):
        raise _ProtocolError(invalid)


def _validate_conversation_record_tool_logs(
    owner_logs: Any,
    display_logs: Any,
    profile_id: str,
    invalid: str,
) -> None:
    if type(owner_logs) is not list:
        if not _same_json_value(owner_logs, display_logs):
            raise _ProtocolError(invalid)
        return
    if type(display_logs) is not list or len(owner_logs) != len(display_logs):
        raise _ProtocolError(invalid)
    for owner_log, display_log in zip(owner_logs, display_logs):
        if type(owner_log) is not dict:
            if not _same_json_value(owner_log, display_log):
                raise _ProtocolError(invalid)
            continue
        if type(display_log) is not dict:
            raise _ProtocolError(invalid)
        owner_has_receipt = "file_edit_receipt" in owner_log
        display_has_receipt = "file_edit_receipt" in display_log
        expected_keys = owner_log.keys() - {"file_edit_receipt"}
        if owner_has_receipt and display_has_receipt:
            raise _ProtocolError(invalid)
        if display_log.keys() != expected_keys | (
            {"file_edit_receipt"} if display_has_receipt else set()
        ):
            raise _ProtocolError(invalid)
        if any(
            not _same_json_value(value, display_log[key])
            for key, value in owner_log.items()
            if key != "file_edit_receipt"
        ):
            raise _ProtocolError(invalid)
        if display_has_receipt:
            receipt = display_log["file_edit_receipt"]
            if (
                type(receipt) is not dict
                or type(receipt.get("profile_id")) is not str
                or receipt["profile_id"] != profile_id
            ):
                raise _ProtocolError(invalid)


def _validate_conversation_record_presentation(
    owner: Mapping[str, Any],
    presentation: Any,
    profile_id: str,
    invalid: str,
) -> None:
    record = owner["conversation"]
    identifier = record.get("id")
    messages = record.get("messages")
    if (
        type(identifier) is not str
        or type(messages) is not list
        or any(type(message) is not dict for message in messages)
        or type(profile_id) is not str
        or not profile_id
        or type(presentation) is not dict
        or presentation.keys() != record.keys() | {"model"}
    ):
        raise _ProtocolError(invalid)
    if not _same_json_value(
        presentation["model"], record.get("model_reference", ""),
    ):
        raise _ProtocolError(invalid)
    display_messages = presentation.get("messages")
    if type(display_messages) is not list or len(display_messages) != len(messages):
        raise _ProtocolError(invalid)
    for owner_message, display_message in zip(messages, display_messages):
        if (
            type(display_message) is not dict
            or display_message.keys() != owner_message.keys() | {"conversation_id"}
            or type(display_message.get("conversation_id")) is not str
            or display_message["conversation_id"] != identifier
        ):
            raise _ProtocolError(invalid)
        for key, value in owner_message.items():
            if key == "conversation_id":
                continue
            if key == "tool_logs":
                _validate_conversation_record_tool_logs(
                    value,
                    display_message[key],
                    profile_id,
                    invalid,
                )
            elif not _same_json_value(value, display_message[key]):
                raise _ProtocolError(invalid)
    for key, value in record.items():
        if key in {"model", "messages"}:
            continue
        if not _same_json_value(value, presentation[key]):
            raise _ProtocolError(invalid)


def _decode_conversation_get_response(
    payload: bytes,
    profile_id: str,
    *,
    presentation_requested: bool,
) -> tuple[dict[str, Any], dict[str, Any] | None]:
    """Decode the unchanged owner plus an optional Shell detail projection."""
    invalid = "native Conversation GET owner result is invalid"
    result = _decode_owner_result(payload, invalid)
    if type(result) is dict and result.keys() == {"owner", "presentation"}:
        if not presentation_requested:
            raise _ProtocolError(invalid)
        owner = result["owner"]
        _validate_conversation_get_owner(owner, invalid)
        _validate_conversation_record_presentation(
            owner, result["presentation"], profile_id, invalid,
        )
        return owner, result["presentation"]
    _validate_conversation_get_owner(result, invalid)
    return result, None


def _validate_conversation_list_presentation(
    owner: Mapping[str, Any], presentation: Any, invalid: str,
) -> None:
    rows = owner["conversations"]
    revision = owner["revision"]
    if (
        type(revision) is not int
        or revision < 0
        or type(presentation) is not dict
        or presentation.keys() != {"conversations", "total", "store_revision"}
        or type(presentation["conversations"]) is not list
        or type(presentation["total"]) is not int
        or presentation["total"] != len(rows)
        or type(presentation["store_revision"]) is not int
        or presentation["store_revision"] != revision
        or len(presentation["conversations"]) != len(rows)
    ):
        raise _ProtocolError(invalid)
    for row, projected in zip(rows, presentation["conversations"]):
        if (
            type(row) is not dict
            or type(row.get("id")) is not str
            or type(projected) is not dict
            or "model" not in projected
            or len(projected) != len(row) + ("model" not in row)
            or any(key not in projected for key in row)
            or any(
                key != "model" and not _same_json_value(value, projected[key])
                for key, value in row.items()
            )
            or not _same_json_value(
                projected["model"], row.get("model_reference", ""),
            )
        ):
            raise _ProtocolError(invalid)


def _decode_conversation_list_response(
    payload: bytes,
    profile_id: str,
    *,
    presentation_requested: bool,
) -> tuple[dict[str, Any], dict[str, Any] | None]:
    """Decode the unchanged owner or a requested, owner-bound presentation."""
    invalid = "native Conversation list owner result is invalid"
    result = _decode_owner_result(payload, invalid)
    if type(result) is dict and result.keys() == {"owner", "presentation"}:
        if not presentation_requested:
            raise _ProtocolError(invalid)
        owner = result["owner"]
        _validate_conversation_list_owner(owner, profile_id, invalid)
        _validate_conversation_list_presentation(owner, result["presentation"], invalid)
        return owner, result["presentation"]
    _validate_conversation_list_owner(result, profile_id, invalid)
    return result, None


def _decode_conversation_append(
    payload: bytes, borrow: NativeConversationAppendRequest,
) -> dict[str, Any]:
    invalid = "native Conversation append owner result is invalid"
    result = _decode_owner_result(payload, invalid)
    request = borrow.request
    if (
        type(result) is not dict
        or set(result) != {"action", "message", "conversation_revision", "store_revision"}
        or result["action"] != "message_appended"
        or not _bounded_revision(result["conversation_revision"], 2)
        or result["conversation_revision"] != request["expected_conversation_revision"] + 1
        or not _bounded_revision(result["store_revision"], 1)
        or type(result["message"]) is not dict
    ):
        raise _ProtocolError(invalid)
    message = result["message"]
    expected = request["message"]
    content = expected["content"] or ""
    if (
        message.get("id") != expected["id"]
        or message.get("role") != expected["role"]
        or type(message.get("content")) is not type(content)
        or message["content"] != content
    ):
        raise _ProtocolError(invalid)
    return result


def _decode_saved_receipt(payload: bytes) -> dict[str, Any]:
    invalid = "native Saved Receipt owner result is invalid"
    result = _decode_owner_result(payload, invalid)
    if (
        type(result) is not dict
        or set(result) != {"receipt"}
        or (result["receipt"] is not None and type(result["receipt"]) is not dict)
    ):
        raise _ProtocolError(invalid)
    return result


def _decode_saved_turn_read(
    payload: bytes, borrow: NativeSavedTurnReadRequest,
) -> dict[str, Any] | None:
    invalid = "native saved Turn read owner result is invalid"
    result = _decode_owner_result(payload, invalid)
    if result is None:
        return None
    if (
        type(result) is not dict
        or result.get("id") != borrow.turn_id
        or result.get("profile_id") != borrow.context.profile_id
    ):
        raise _ProtocolError(invalid)
    return result


def _decode_turn_start(
    payload: bytes,
    borrow: NativeSavedTurnStartRequest,
    *,
    publication_possible: bool,
) -> dict[str, Any]:
    invalid = "native saved Turn start owner result is invalid"
    result = _decode_owner_result(payload, invalid)
    if (
        type(result) is not dict
        or set(result) != {"claimed", "turn"}
        or result["claimed"] is not (borrow.action == "claim" and publication_possible)
        or type(result["turn"]) is not dict
    ):
        raise _ProtocolError(invalid)
    turn = result["turn"]
    published_status = "running" if borrow.action == "claim" else "queued"
    if (
        turn.get("id") != borrow.turn_id
        or turn.get("profile_id") != borrow.context.profile_id
        or turn.get("conversation_id") != borrow.conversation_id
        or type(turn.get("conversation_revision")) is not int
        or turn["conversation_revision"] != borrow.conversation_revision
        or turn.get("input_digest") != borrow.input_digest
        or (publication_possible and turn.get("status") != published_status)
    ):
        raise _ProtocolError(invalid)
    return result


def _decode_turn_settlement(
    payload: bytes, borrow: NativeSavedTurnSettlementRequest,
) -> dict[str, Any]:
    invalid = "native saved-turn settlement owner result is invalid"
    result = _decode_owner_result(payload, invalid)
    if (
        type(result) is not dict
        or result.get("id") != borrow.turn_id
        or result.get("profile_id") != borrow.context.profile_id
        or result.get("input_digest") != borrow.input_digest
        or result.get("status") != "completed"
        or type(result.get("request_id")) is not str
        or not result["request_id"].startswith("saved-turn.")
        or type(result.get("revision")) is not int
        or result["revision"] < 1
        or type(result.get("result_reference")) is not dict
        or type(result["result_reference"].get("conversation_revision")) is not int
        or result["result_reference"] != borrow.result_reference
    ):
        raise _ProtocolError(invalid)
    return result


def _decode_turn_cancellation(
    payload: bytes,
    borrow: NativeSavedTurnCancellationRequest,
) -> dict[str, Any]:
    invalid = "native saved Turn cancellation owner result is invalid"
    result = _decode_owner_result(payload, invalid)
    if (
        type(result) is not dict
        or result.get("id") != borrow.turn_id
        or result.get("profile_id") != borrow.context.profile_id
        or type(result.get("request_id")) is not str
        or _SAVED_TURN_REQUEST_ID.fullmatch(result["request_id"]) is None
    ):
        raise _ProtocolError(invalid)

    if borrow.action == "confirm":
        # The legacy owner treats an already-cancelled row as an idempotent
        # replay even if it predates a cancellation-request event.
        if result.get("status") != "cancelled":
            raise _ProtocolError(invalid)
        return result

    events = result.get("events")
    if (
        result.get("status") not in {"queued", "running", "waiting"}
        or type(events) is not list
        or any(type(event) is not dict for event in events)
        or not any(
            event.get("name") == "turn.cancellation_requested" for event in events
        )
    ):
        # With no publication permit, a valid result can only be the legacy
        # owner's no-write replay of a request already recorded in the row.
        # After the permit, the same event proves the new request was retained.
        raise _ProtocolError(invalid)
    return result


def _decode_guidance_stop(
    payload: bytes,
    borrow: NativeGuidanceStopRequest,
    *,
    publication_possible: bool,
) -> dict[str, Any] | None:
    invalid = "native guidance stop owner result is invalid"
    result = _decode_owner_result(payload, invalid)
    if result is None:
        if (
            payload != b"null"
            or borrow.expected_active_turn_id is not None
            or publication_possible
        ):
            raise _ProtocolError(invalid)
        return None
    if (
        type(result) is not dict
        or set(result) != {"active_turn_id", "cancelled_guidance"}
    ):
        raise _ProtocolError(invalid)
    active_turn_id = result["active_turn_id"]
    cancelled_guidance = result["cancelled_guidance"]
    if (
        (
            active_turn_id is not None
            and not is_native_saved_turn_start_identifier(active_turn_id)
        )
        or active_turn_id != borrow.expected_active_turn_id
        or type(cancelled_guidance) is not int
        or not 0 <= cancelled_guidance <= _U64_MAX
        or (active_turn_id is None and cancelled_guidance == 0)
        or (cancelled_guidance > 0 and not publication_possible)
    ):
        raise _ProtocolError(invalid)
    return result


def _decode_conversation_confirmation(
    payload: bytes,
    borrow: NativeConversationConfirmationRequest,
    *,
    publication_possible: bool,
) -> dict[str, Any]:
    invalid = "native Conversation confirmation owner result is invalid"
    result = _decode_owner_result(payload, invalid)
    if (
        type(result) is not dict
        or set(result) != {
            "confirmed", "conversation_id", "conversation_revision", "store_revision",
        }
        or result["conversation_id"] != borrow.terminal["conversation_id"]
        or type(result["confirmed"]) is not bool
        or (publication_possible and not result["confirmed"])
        or not _bounded_revision(result["conversation_revision"], 1)
        or not _bounded_revision(result["store_revision"], 0)
    ):
        raise _ProtocolError(invalid)
    return result


def _decode_model_resolve(payload: bytes, identifier: str) -> dict[str, Any]:
    invalid = "native Model Resolve owner result is invalid"
    result = _decode_owner_result(payload, invalid)
    if (
        type(result) is not dict
        or set(result) != {
            "requested_id", "resolved_profile_id", "aliased", "profile",
            "store_revision",
        }
        or result["requested_id"] != identifier
        or type(result["resolved_profile_id"]) is not str
        or result["aliased"] is not (result["resolved_profile_id"] != identifier)
        or type(result["profile"]) is not dict
    ):
        raise _ProtocolError(invalid)
    return result


def _decode_model_save(payload: bytes) -> dict[str, Any]:
    invalid = "native Model Settings owner result is invalid"
    result = _decode_owner_result(payload, invalid)
    if (
        type(result) is not dict
        or set(result) != {"action", "store_revision", "profile"}
        or result["action"] != "saved"
        or type(result["store_revision"]) is not int
        or type(result["profile"]) is not dict
    ):
        raise _ProtocolError(invalid)
    profile = result["profile"]
    if type(profile.get("enabled")) is not bool or any(
        not isinstance(profile.get(key), str) or not profile[key].strip()
        for key in ("model_profile_id", "model_id", "display_name")
    ):
        raise _ProtocolError(invalid)
    pending: list[Any] = [result]
    nodes = 0
    while pending:
        value = pending.pop()
        nodes += 1
        children: Collection[Any]
        if isinstance(value, dict):
            nodes += len(value)  # Include the object keys in the node budget.
            children = value.values()
        elif isinstance(value, list):
            children = value
        else:
            continue
        if nodes + len(pending) + len(children) > _MODEL_SAVE_MAX_NODES:
            raise _ProtocolError(invalid)
        pending.extend(children)
    return result


class _Exchange:
    def __init__(
        self,
        connection: socket.socket,
        plan_limit: int,
        *,
        permits_publication: bool,
        conversation_mutation: bool,
        requires_body_ready: bool,
        public_provider_prepare: bool = False,
        provider_remote_publication: bool = False,
        provider_model_access_publication: bool = False,
        conversation_title_update: bool = False,
        model_access_effect_validation: bool = False,
        ai_routing: bool = False,
        read_only_body: bool = False,
        model_access_projection: bool = False,
        conversation_complete: bool = False,
        mcp_gateway: bool = False,
        media_inspect: bool = False,
        ui_model_state_write: bool = False,
        ui_model_state_read: bool = False,
        ui_preferences_write: bool = False,
        file_list: bool = False,
        file_search: bool = False,
        ui_settings_view: bool = False,
        saved_input: bool = False,
        scheduled_source_ledger: bool = False,
        job_dispatch_status: bool = False,
        saved_calculator: bool = False,
        permits_dispatch: bool = False,
        accepts_projected_local_chat: bool = False,
        compiles_local_chat_request: bool = False,
        compiles_local_chat_policy: bool = False,
        legacy_failure: bytes | None = None,
    ) -> None:
        self.connection = connection
        self.plan_limit = plan_limit
        self.permits_publication = permits_publication
        self.permits_dispatch = permits_dispatch
        self.accepts_projected_local_chat = accepts_projected_local_chat
        self.requires_body_ready = requires_body_ready
        self.ai_routing = ai_routing
        self.file_list = file_list
        self.file_search = file_search
        self.ui_settings_view = ui_settings_view
        self.saved_calculator = saved_calculator
        self.read_only_body = ai_routing or read_only_body
        self.legacy_failure = legacy_failure or (
            _JOB_DISPATCH_STATUS_LEGACY_CODEC
            if job_dispatch_status
            else _CONVERSATION_LEGACY_READ_FAILURE
            if conversation_mutation
            else _LEGACY_READ_FAILURE
        )
        self.failure_codes = _FAILURES
        if file_search:
            self.failure_codes |= {self.legacy_failure}
        if permits_dispatch:
            self.failure_codes |= {b"invalid-response"}
        if compiles_local_chat_request:
            self.failure_codes |= {_LEGACY_REQUEST_FAILURE}
        if compiles_local_chat_policy:
            self.failure_codes |= _LOCAL_CHAT_POLICY_FAILURES
        if conversation_complete:
            self.failure_codes = _CONVERSATION_COMPLETE_FAILURES
        elif mcp_gateway:
            self.failure_codes = _MCP_GATEWAY_FAILURES
        elif media_inspect:
            self.failure_codes = _MEDIA_INSPECT_FAILURES
        if (
            not requires_body_ready or ai_routing or model_access_projection or saved_input
            or job_dispatch_status or ui_settings_view
        ):
            self.failure_codes |= {self.legacy_failure}
        if conversation_mutation or (
            (saved_input or scheduled_source_ledger or job_dispatch_status)
            and permits_publication
        ) or ui_model_state_write:
            self.failure_codes |= {_PUBLICATION_UNCONFIRMED}
        if ui_model_state_write:
            self.failure_codes |= _UI_MODEL_STATE_RECOVERY_REJECTIONS
        if ui_model_state_read or ui_model_state_write:
            self.failure_codes |= {b"settings-corrupt"}
        if ui_preferences_write:
            self.failure_codes = {
                b"invalid", b"denied", b"conflict", b"settings-corrupt",
                b"legacy-read-required", _PUBLICATION_UNCONFIRMED,
            }
        elif saved_calculator:
            self.failure_codes = _SAVED_CALCULATOR_FAILURES
        if public_provider_prepare:
            self.failure_codes |= (
                _PROVIDER_PUBLIC_PREPARE_SOURCE_FAILURES | {self.legacy_failure}
            )
        if model_access_effect_validation:
            self.failure_codes = _FAILURES | _MODEL_ACCESS_EFFECT_VALIDATION_FAILURES
        if provider_remote_publication:
            self.failure_codes = _FAILURES | {
                _PUBLICATION_UNCONFIRMED, _PROVIDER_REMOTE_PUBLICATION_PRECLOCK,
            } | _PROVIDER_REMOTE_PUBLICATION_SOURCE_FAILURES
        if provider_model_access_publication:
            self.failure_codes = _FAILURES | {
                _PUBLICATION_UNCONFIRMED, _PROVIDER_MODEL_ACCESS_PUBLICATION_PRECLOCK,
                _PROVIDER_MODEL_ACCESS_REPLACEMENT_REPORTED,
            } | _PROVIDER_MODEL_ACCESS_PUBLICATION_FAILURES
        if conversation_title_update:
            self.failure_codes = _FAILURES | {
                _PUBLICATION_UNCONFIRMED, _CONVERSATION_TITLE_PRECLOCK,
                _CONVERSATION_TITLE_REPLACEMENT_REPORTED,
            } | _CONVERSATION_TITLE_SOURCE_FAILURES
        self.failure_limit = max(map(len, self.failure_codes))
        self.frame_header = bytearray(_FRAME.size)
        self.frame_payload: bytearray | None = None
        self.frame_received = 0
        self.partial_write = False
        self.started = False
        self.terminal = False
        self.entered_live_phase = False
        self.publication_possible = False
        self.confirmed_ui_model_state_rejection: NativeUiModelStateFailure | None = None
        self.confirmed_title_replacement_reported: (
            NativeConversationTitleReplacementReported | None
        ) = None
        self.confirmed_model_access_replacement_reported: (
            NativeProviderModelAccessReplacementReported | None
        ) = None
        self.dispatch_possible = False
        self.dispatch_permitted = False

    def send(
        self, tag: int, payload: bytes, wait_seconds: Callable[[], float],
    ) -> None:
        frame = memoryview(_FRAME.pack(tag, len(payload)) + payload)
        while frame:
            self.connection.settimeout(wait_seconds())
            try:
                sent = self.connection.send(frame)
            except TimeoutError:
                continue
            if not sent:
                raise _ProtocolError("native Provider preparation connection closed")
            frame = frame[sent:]
            self.partial_write = bool(frame)

    def _receive_into(
        self, buffer: bytearray, wait_seconds: Callable[[], float],
    ) -> None:
        view = memoryview(buffer)
        while self.frame_received < len(view):
            self.connection.settimeout(wait_seconds())
            try:
                end = len(view)
                if self.file_list or self.file_search:
                    end = min(end, self.frame_received + _FILE_LIST_READ_CHUNK_BYTES)
                count = self.connection.recv_into(view[self.frame_received:end])
            except TimeoutError:
                continue
            if not count:
                raise _ProtocolError("native Provider preparation connection closed")
            self.frame_received += count

    def receive(self, wait_seconds: Callable[[], float]) -> tuple[int, bytes]:
        if self.frame_payload is None:
            self._receive_into(self.frame_header, wait_seconds)
        tag, size = _FRAME.unpack(self.frame_header)
        limit = self.plan_limit if tag == _PLAN else _INBOUND_LIMITS.get(tag)
        if tag == _FAILURE:
            limit = self.failure_limit
        elif tag == _PROJECTED_LOCAL_CHAT and self.accepts_projected_local_chat:
            limit = self.plan_limit
        elif tag == _PUBLISH_CHECK and self.permits_publication:
            limit = 0
        elif tag == _DISPATCH_CHECK and self.permits_dispatch:
            limit = 0
        elif tag == _BODY_READY and self.requires_body_ready:
            limit = 0
        if limit is None or size > limit:
            raise _ProtocolError("native Provider preparation frame is invalid")
        if self.frame_payload is None:
            # Keep progress across a failed lease check so cleanup can finish
            # draining a partial frame before recognizing terminal proof.
            self.frame_payload = bytearray(size)
            self.frame_received = 0
        self._receive_into(self.frame_payload, wait_seconds)
        payload = bytes(self.frame_payload)
        self.frame_payload = None
        self.frame_received = 0
        return tag, payload

    def cancel_and_confirm(self) -> None:
        deadline = time.monotonic() + _CLEANUP_SECONDS

        def wait_seconds() -> float:
            remaining = deadline - time.monotonic()
            if remaining <= 0:
                raise TimeoutError
            return min(_POLL_SECONDS, remaining)

        try:
            if self.partial_write:
                # A CANCEL header inside an incomplete payload is just more data.
                # Stop writing so the Launcher sees EOF and cancels its worker.
                self.connection.shutdown(socket.SHUT_WR)
            else:
                self.send(_CANCEL, b"", wait_seconds)
        except (OSError, _ProtocolError):
            # The Launcher may have closed its receive side after sending proof.
            pass
        try:
            while True:
                tag, payload = self.receive(wait_seconds)
                if tag == _FAILURE and payload in self.failure_codes:
                    if self.dispatch_possible and payload in _LOCAL_CHAT_POLICY_FAILURES:
                        break
                    return
                if (tag == _PLAN and (
                    self.dispatch_possible or (self.read_only_body and self.entered_live_phase)
                    or (self.saved_calculator and self.publication_possible)
                )) or (
                    tag == _PROJECTED_LOCAL_CHAT and self.dispatch_permitted
                ):
                    # The worker already finished. The caller still discards the
                    # result because its live guard failed before acceptance.
                    return
                if not (
                    tag == _CHECK
                    or (tag == _PUBLISH_CHECK and self.permits_publication)
                    or (tag == _DISPATCH_CHECK and self.permits_dispatch)
                    or (tag == _BODY_READY and self.requires_body_ready)
                ):
                    break
        except (OSError, _ProtocolError):
            pass
        raise _ProtocolError("native Provider preparation cleanup was unconfirmed")

    def run_saved_local_chat(
        self,
        borrow: NativeSavedLocalChatRequest,
        start: bytes,
        wait_seconds: Callable[[], float],
    ) -> bytes | dict[str, Any] | None:
        self.send(_START, start, wait_seconds)
        self.started = True
        body_ready = False
        entered_live_phase = False
        while True:
            tag, payload = self.receive(wait_seconds)
            if tag == _FAILURE and payload in self.failure_codes:
                if payload in _LOCAL_CHAT_POLICY_FAILURES and (
                    not body_ready or self.dispatch_possible
                ):
                    raise _ProtocolError(
                        "native saved local chat policy result is out of order",
                    )
                self.terminal = True
                wait_seconds()
                if (
                    payload == _LEGACY_REQUEST_FAILURE
                    and borrow.compile_request
                    and body_ready
                    and not self.dispatch_possible
                ):
                    return None
                raise NativeSavedLocalChatFailure(payload.decode("ascii"))
            if tag == _INAPPLICABLE and not body_ready:
                self.terminal = True
                wait_seconds()
                return None
            if tag == _BODY_READY and not body_ready:
                body_ready = True
                self.send(_SAVED_LOCAL_CHAT_INPUT, borrow.input, wait_seconds)
            elif tag == _CHECK and body_ready:
                self.send(_LIVE, b"", wait_seconds)
                entered_live_phase = True
            elif (
                tag == _DISPATCH_CHECK
                and entered_live_phase
                and not self.dispatch_possible
            ):
                wait_seconds()
                borrow.assert_dispatch()
                # The authority callback may block while it rechecks the binding.
                wait_seconds()
                self.dispatch_possible = True
                borrow.mark_dispatch_possible()
                self.send(_DISPATCH_PERMIT, b"", wait_seconds)
                self.dispatch_permitted = True
            elif tag == _PROJECTED_LOCAL_CHAT and self.dispatch_permitted:
                self.terminal = True
                wait_seconds()
                result = _decode_projected_local_chat(payload, borrow.role)
                wait_seconds()
                return result
            elif tag == _PLAN and self.dispatch_possible:
                self.terminal = True
                wait_seconds()
                return payload
            else:
                raise _ProtocolError("native saved local chat frame is out of order")

    def run_saved_calculator(
        self,
        borrow: NativeSavedCalculatorRequest,
        start: bytes,
        body_input: bytes,
        wait_seconds: Callable[[], float],
        post_permit_wait_seconds: Callable[[], float],
    ) -> NativeSavedCalculatorResult:
        """Settle one retained operation; never read Authority while Rust writes."""
        self.send(_START, start, wait_seconds)
        self.started = True
        body_ready = False
        entered_live_phase = False
        final_live = False
        body = body_input
        while True:
            wait = post_permit_wait_seconds if self.publication_possible else wait_seconds
            tag, payload = self.receive(wait)
            if tag == _FAILURE and payload in self.failure_codes:
                self.terminal = True
                if self.publication_possible:
                    raise NativeSavedCalculatorPublicationUnconfirmed(
                        "permitted Calculator settlement did not return a receipt"
                    )
                raise NativeSavedCalculatorFailure(payload.decode("ascii"))
            if tag == _INAPPLICABLE:
                self.terminal = True
                if self.publication_possible:
                    raise NativeSavedCalculatorPublicationUnconfirmed(
                        "permitted Calculator settlement was not applicable"
                    )
                raise NativeSavedCalculatorFailure("unavailable")
            if tag == _BODY_READY and not body_ready and not self.publication_possible:
                body_ready = True
                self.send(_ORCHESTRATION_INPUT, body, wait_seconds)
                body = b""
                continue
            if tag == _CHECK and body_ready and not final_live:
                if not self.publication_possible:
                    borrow.assert_current()
                    self.send(_LIVE, b"", wait_seconds)
                    entered_live_phase = True
                    continue
                # This is the explicit check after Rust has closed its writer.
                # It is the first full Host guard after PUBLISH_PERMIT.
                borrow.assert_current()
                self.send(_LIVE, b"", wait_seconds)
                final_live = True
                continue
            if (
                tag == _PUBLISH_CHECK
                and body_ready
                and entered_live_phase
                and not self.publication_possible
            ):
                # Do the full Host check at the commit boundary. From the
                # successful permit onward all socket waits are DB-free.
                borrow.assert_current()
                wait_seconds()
                self.send(_PUBLISH_PERMIT, b"", post_permit_wait_seconds)
                self.publication_possible = True
                continue
            if tag == _PLAN and self.publication_possible and final_live:
                self.terminal = True
                post_permit_wait_seconds()
                try:
                    return _decode_saved_calculator_result(payload)
                except (_ProtocolError, ValueError):
                    raise NativeSavedCalculatorPublicationUnconfirmed(
                        "permitted Calculator settlement receipt is invalid"
                    ) from None
            raise _ProtocolError("native saved Calculator frame is out of order")

    def run(
        self,
        borrow: _NativeBorrow,
        deadline_ns: int,
        wait_seconds: Callable[[], float],
        *,
        body_input: bytes | None = None,
        file_list_workspace: dict[str, Any] | None = None,
        file_search_workspace: dict[str, Any] | None = None,
        file_read_workspace: dict[str, Any] | None = None,
        prepared_start: bytes | None = None,
    ) -> (
        dict[str, Any] | bytes | str | tuple[bytes, int] | NativeMediaFileStat
        | None | NativeJobDispatchStatusFinal
    ):
        conversation_title_update = isinstance(borrow, NativeConversationTitleRequest)
        conversation_append = isinstance(borrow, NativeConversationAppendRequest)
        provider_remote_publication = isinstance(
            borrow, NativeProviderRemotePublicationRequest,
        )
        provider_model_access_publication = isinstance(
            borrow, NativeProviderModelAccessPublicationRequest,
        )
        model_access_effect_validation = isinstance(
            borrow, NativeModelAccessEffectValidationRequest,
        )
        public_prepare = (
            isinstance(borrow, NativeProviderPrepareBorrow)
            and borrow.public_request_digest is not None
        )
        ui_settings_view = isinstance(borrow, NativeUiSettingsViewRequest)
        scheduled_source_ledger = isinstance(borrow, NativeScheduledSourceLedgerRequest)
        job_dispatch_status = isinstance(borrow, NativeJobDispatchStatusRequest)
        guidance_stop = isinstance(borrow, NativeGuidanceStopRequest)
        ui_model_state = isinstance(borrow, NativeUiModelStateRequest)
        ui_preferences_write = isinstance(borrow, NativeUiPreferencesRequest)
        ui_model_state_permit_sent = False
        conversation_title_permit_sent = False
        model_access_publication_permit_sent = False
        model_access_publication_final_live = False
        saved_input_digest = None
        proposed_saved_input_digest = None
        if isinstance(borrow, NativeSavedOrchestrationRequest) and body_input is None:
            body_input = _saved_orchestration_input(borrow)
        elif isinstance(borrow, NativeSavedInputRequest):
            wait_seconds()
            body_input, saved_input_digest, proposed_saved_input_digest = (
                _saved_input_body(borrow)
            )
        if prepared_start is None:
            try:
                start = _start_payload(
                    borrow, deadline_ns,
                    body_input_bytes=len(body_input or b""),
                    file_list_workspace=(
                        file_list_workspace
                        if isinstance(borrow, NativeFileListRequest) else None
                    ),
                    file_search_workspace=(
                        file_search_workspace
                        if isinstance(borrow, NativeFileSearchRequest) else None
                    ),
                    file_read_workspace=(
                        file_read_workspace
                        if isinstance(borrow, NativeFileReadRequest) else None
                    ),
                )
            except NativeProviderRegistryRequiresLegacyRead:
                wait_seconds()
                raise
        else:
            start = prepared_start
        start_tag = (
            _START_UI_PREFERENCES
            if ui_preferences_write
            else _START_APPEND if conversation_append else _START
        )
        self.send(start_tag, start, wait_seconds)
        self.started = True
        conversation_get = isinstance(borrow, NativeConversationGetRequest)
        conversation_list = isinstance(borrow, NativeConversationListRequest)
        turn_cancellation = isinstance(borrow, NativeSavedTurnCancellationRequest)
        model_access_projection = (
            borrow.model_access_projection if isinstance(borrow, NativeProviderSnapshotRequest)
            else None
        )
        while True:
            tag, payload = self.receive(wait_seconds)
            if (
                tag == _FAILURE
                and ui_preferences_write
                and self.publication_possible
            ):
                self.terminal = True
                raise _ProtocolError(
                    "native UI Preferences failure arrived after its permit",
                )
            if (
                tag == _FAILURE and public_prepare
                and payload in _PROVIDER_PUBLIC_PREPARE_SOURCE_FAILURES
                and not self.entered_live_phase
            ):
                raise _ProtocolError(
                    "native public Provider source rejection is out of order"
                )
            if (
                tag == _FAILURE and model_access_effect_validation
                and payload in _MODEL_ACCESS_EFFECT_VALIDATION_FAILURES
            ):
                if not self.entered_live_phase:
                    raise _ProtocolError(
                        "native Model Access validation rejection is out of order"
                    )
                self.terminal = True
                wait_seconds()
                raise NativeModelAccessEffectValidationFailure(payload.decode("ascii"))
            if (
                tag == _FAILURE and model_access_effect_validation
                and payload == b"denied"
            ):
                self.terminal = True
                wait_seconds()
                raise PermissionError("native Model Access validation is denied")
            if tag == _FAILURE and conversation_title_update:
                if payload == _CONVERSATION_TITLE_REPLACEMENT_REPORTED:
                    if (
                        not conversation_title_permit_sent or not self.entered_live_phase
                    ):
                        raise _ProtocolError(
                            "native Conversation replacement reply is out of order",
                        )
                    self.terminal = True
                    wait_seconds()
                    self.confirmed_title_replacement_reported = (
                        NativeConversationTitleReplacementReported()
                    )
                    raise self.confirmed_title_replacement_reported
                if payload in _CONVERSATION_TITLE_SOURCE_FAILURES or (
                    payload == _CONVERSATION_TITLE_PRECLOCK
                ):
                    if not self.entered_live_phase or self.publication_possible:
                        raise _ProtocolError(
                            "native Conversation title rejection is out of order",
                        )
                    self.terminal = True
                    wait_seconds()
                    if payload == _CONVERSATION_TITLE_PRECLOCK:
                        raise NativeConversationTitleUnsupported(
                            "native Conversation title requires the original owner",
                        )
                    raise NativeConversationTitleFailure(payload.decode("ascii"))
                if payload in self.failure_codes:
                    self.terminal = True
                    wait_seconds()
                    if self.publication_possible:
                        raise NativeConversationTitleUnconfirmed(
                            "native Conversation title publication was not confirmed",
                        )
                    raise PermissionError("native Conversation title update is denied")
            if tag == _FAILURE and provider_remote_publication:
                if payload in _PROVIDER_REMOTE_PUBLICATION_SOURCE_FAILURES or (
                    payload == _PROVIDER_REMOTE_PUBLICATION_PRECLOCK
                ):
                    if not self.entered_live_phase or self.publication_possible:
                        raise _ProtocolError(
                            "native Provider publication rejection is out of order"
                        )
                    self.terminal = True
                    wait_seconds()
                    if payload == _PROVIDER_REMOTE_PUBLICATION_PRECLOCK:
                        raise NativeProviderRemotePublicationUnsupported(
                            "native Provider publication requires the original owner"
                        )
                    raise NativeProviderRemotePublicationFailure(payload.decode("ascii"))
                if payload in self.failure_codes:
                    self.terminal = True
                    wait_seconds()
                    if self.publication_possible:
                        raise NativeProviderRemotePublicationUnconfirmed(
                            "native Provider publication was not confirmed"
                        )
                    raise PermissionError("native Provider publication is denied")
            if tag == _FAILURE and provider_model_access_publication:
                if payload == _PROVIDER_MODEL_ACCESS_REPLACEMENT_REPORTED:
                    if not model_access_publication_final_live:
                        raise _ProtocolError(
                            "native Model Access replacement reply is out of order"
                        )
                    self.terminal = True
                    wait_seconds()
                    self.confirmed_model_access_replacement_reported = (
                        NativeProviderModelAccessReplacementReported()
                    )
                    raise self.confirmed_model_access_replacement_reported
                if payload in _PROVIDER_MODEL_ACCESS_PUBLICATION_FAILURES or (
                    payload == _PROVIDER_MODEL_ACCESS_PUBLICATION_PRECLOCK
                ):
                    if not self.entered_live_phase or self.publication_possible:
                        raise _ProtocolError(
                            "native Model Access publication rejection is out of order"
                        )
                    self.terminal = True
                    wait_seconds()
                    if payload == _PROVIDER_MODEL_ACCESS_PUBLICATION_PRECLOCK:
                        raise NativeProviderModelAccessPublicationUnsupported(
                            "native Model Access publication requires the original owner"
                        )
                    raise NativeProviderModelAccessPublicationFailure(
                        payload.decode("ascii")
                    )
                if payload in self.failure_codes:
                    self.terminal = True
                    wait_seconds()
                    if self.publication_possible:
                        raise NativeProviderModelAccessPublicationUnconfirmed(
                            "native Model Access publication was not confirmed"
                        )
                    raise PermissionError("native Model Access publication is denied")
            if tag == _FAILURE and (
                payload in self.failure_codes
                or (
                    public_prepare
                    and payload in _PROVIDER_PUBLIC_PREPARE_SOURCE_FAILURES
                )
            ):
                self.terminal = True
                if (
                    public_prepare
                    and payload in _PROVIDER_PUBLIC_PREPARE_SOURCE_FAILURES
                ):
                    wait_seconds()
                    raise NativeProviderPublicPrepareFailure(payload.decode("ascii"))
                if public_prepare and payload in {b"invalid", b"denied", b"conflict"}:
                    if payload != b"denied" and not self.entered_live_phase:
                        raise _ProtocolError(
                            "native public Provider rejection is out of order",
                        )
                    wait_seconds()
                    raise NativeProviderPublicPrepareFailure(payload.decode("ascii"))
                if ui_settings_view and payload == _LEGACY_READ_FAILURE:
                    if not self.entered_live_phase:
                        raise _ProtocolError(
                            "native UI Settings view legacy-read reply is out of order",
                        )
                    wait_seconds()
                    raise NativeUiSettingsViewUnsupported(
                        "native UI Settings view requires the legacy reader",
                    )
                if ui_settings_view and payload in {
                    b"invalid", b"limit-exceeded", b"denied", b"unavailable",
                }:
                    wait_seconds()
                    raise NativeUiSettingsViewFailure(payload.decode("ascii"))
                if ui_preferences_write:
                    if payload == _LEGACY_READ_FAILURE:
                        if not self.entered_live_phase:
                            raise _ProtocolError(
                                "native UI Preferences legacy-read "
                                "reply is out of order",
                            )
                        wait_seconds()
                        raise NativeUiPreferencesUnsupported(
                            "native UI Preferences owner requires the legacy codec",
                        )
                    if payload in {
                        b"invalid", b"denied", b"conflict", b"settings-corrupt",
                    }:
                        if not self.entered_live_phase:
                            raise _ProtocolError(
                                "native UI Preferences rejection is out of order",
                            )
                        wait_seconds()
                        raise NativeUiPreferencesFailure(payload.decode("ascii"))
                    raise _ProtocolError(
                        "native UI Preferences prepublication failure is invalid",
                    )
                if (
                    payload == self.legacy_failure
                    and self.entered_live_phase
                    and not self.publication_possible
                ):
                    wait_seconds()
                    if isinstance(borrow, NativeFileSearchRequest):
                        raise NativeFileSearchFailure(payload.decode("ascii"))
                    if job_dispatch_status:
                        raise NativeJobDispatchStatusLegacyCodec(
                            "native Broker status requires the compatibility codec",
                        )
                    raise NativeProviderRegistryRequiresLegacyRead(
                        "owner requires a legacy read outside the native envelope",
                    )
                if payload != self.legacy_failure:
                    if (
                        isinstance(borrow, NativeSavedInputRequest)
                        and self.entered_live_phase
                        and not self.publication_possible
                        and payload != _PUBLICATION_UNCONFIRMED
                    ):
                        wait_seconds()
                        raise NativeSavedInputFailure(payload.decode("ascii"))
                    if isinstance(borrow, NativeConversationCompleteRequest):
                        wait_seconds()
                        raise NativeConversationCompleteFailure(
                            borrow.phase, payload.decode("ascii"),
                        )
                    if isinstance(borrow, NativeMcpGatewayRequest):
                        wait_seconds()
                        raise NativeMcpGatewayFailure(
                            borrow.phase, payload.decode("ascii"),
                        )
                    if isinstance(borrow, NativeMediaInspectRequest):
                        wait_seconds()
                        raise NativeMediaInspectFailure(
                            borrow.phase, payload.decode("ascii"),
                        )
                    if isinstance(borrow, _NativeMediaFileRequest):
                        wait_seconds()
                        raise NativeMediaInspectFailure(
                            borrow.phase, payload.decode("ascii"),
                        )
                    if isinstance(borrow, NativeFileListRequest):
                        wait_seconds()
                        raise NativeFileListFailure(payload.decode("ascii"))
                    if isinstance(borrow, NativeFileSearchRequest):
                        wait_seconds()
                        raise NativeFileSearchFailure(payload.decode("ascii"))
                    if isinstance(borrow, NativeFileReadRequest):
                        wait_seconds()
                        raise NativeFileReadFailure(payload.decode("ascii"))
                    if scheduled_source_ledger:
                        wait_seconds()
                        if payload in (b"invalid", b"limit-exceeded"):
                            raise ValueError("native Calendar source ledger input or result is invalid")
                        if payload == b"denied":
                            raise PermissionError("native Calendar source ledger operation denied")
                    if isinstance(borrow, NativeSavedOrchestrationRequest):
                        wait_seconds()
                        raise NativeSavedOrchestrationFailure(payload.decode("ascii"))
                    if self.ai_routing:
                        wait_seconds()
                        raise NativeAiRoutingFailure(payload.decode("ascii"))
                    if self.entered_live_phase and isinstance(
                        borrow, NativeSavedTurnReadRequest,
                    ):
                        wait_seconds()
                        raise NativeSavedTurnReadFailure(payload.decode("ascii"))
                    if isinstance(borrow, NativeModelSaveRequest):
                        wait_seconds()
                        raise NativeModelSaveFailure(payload.decode("ascii"))
                    if payload == b"settings-corrupt":
                        if (
                            ui_model_state and self.entered_live_phase
                            and not self.publication_possible
                        ):
                            wait_seconds()
                            raise NativeUiModelStateFailure("settings-corrupt")
                        raise _ProtocolError(
                            "native Model State corruption reply is out of order"
                        )
                    if payload in _UI_MODEL_STATE_RECOVERY_REJECTIONS:
                        if not ui_model_state_permit_sent:
                            raise _ProtocolError(
                                "native Model State recovery reply is out of order"
                            )
                        wait_seconds()
                        self.confirmed_ui_model_state_rejection = NativeUiModelStateFailure(
                            payload.decode("ascii"),
                        )
                        raise self.confirmed_ui_model_state_rejection
                    if ui_model_state and payload in {
                        b"invalid", b"denied", b"conflict",
                    }:
                        if payload != b"denied" and (
                            not self.entered_live_phase or self.publication_possible
                        ):
                            raise _ProtocolError(
                                "native Model State rejection is out of order"
                            )
                        wait_seconds()
                        raise NativeUiModelStateFailure(payload.decode("ascii"))
                    if isinstance(borrow, NativeSavedTurnStartRequest):
                        wait_seconds()
                        raise NativeSavedTurnStartFailure(payload.decode("ascii"))
                    if isinstance(borrow, NativeSavedTurnCancellationRequest):
                        wait_seconds()
                        raise NativeSavedTurnCancellationFailure(
                            payload.decode("ascii"),
                        )
                    if isinstance(borrow, NativeGuidanceStopRequest):
                        wait_seconds()
                        raise NativeSavedTurnCancellationFailure(
                            payload.decode("ascii"),
                        )
                    if isinstance(borrow, NativeSavedTurnSettlementRequest):
                        wait_seconds()
                        raise NativeSavedTurnSettlementFailure(payload.decode("ascii"))
                    if conversation_append and payload != _PUBLICATION_UNCONFIRMED:
                        wait_seconds()
                        raise NativeConversationAppendFailure(payload.decode("ascii"))
                    if (
                        isinstance(borrow, NativeConversationConfirmationRequest)
                        and payload != _PUBLICATION_UNCONFIRMED
                    ):
                        wait_seconds()
                        raise NativeConversationConfirmationFailure(
                            payload.decode("ascii"),
                        )
                if (
                    self.entered_live_phase
                    and payload in (b"not-found", b"invalid", b"denied")
                ):
                    if model_access_projection is not None:
                        wait_seconds()
                        if payload == b"invalid":
                            raise ValueError("native Model Access input or data is invalid")
                        raise PermissionError("native Model Access connection is unavailable")
                    if conversation_get or conversation_list:
                        wait_seconds()
                        raise NativeConversationGetFailure(payload.decode("ascii"))
                    if isinstance(borrow, NativeSavedReceiptRequest):
                        wait_seconds()
                        raise NativeSavedReceiptFailure(payload.decode("ascii"))
                    if isinstance(borrow, NativeModelResolveRequest):
                        wait_seconds()
                        raise NativeModelResolveFailure(payload.decode("ascii"))
                raise _ProtocolError(
                    f"native Provider preparation failed ({payload.decode('ascii')})"
                )
            if (
                (
                    self.read_only_body or saved_input_digest is not None
                    or scheduled_source_ledger or job_dispatch_status
                )
                and tag == _PLAN and self.entered_live_phase
            ):
                # The Launcher sends PLAN only after the funded worker drains.
                self.terminal = True
            # Sending a frame checks the guard before its first byte and on
            # every retry. These replies do no local work before that check.
            if tag == _BODY_READY and body_input is not None:
                self.send(_ORCHESTRATION_INPUT, body_input, wait_seconds)
                body_input = None
                continue
            if tag == _CHECK and body_input is None:
                self.send(_LIVE, b"", wait_seconds)
                self.entered_live_phase = True
                if model_access_publication_permit_sent:
                    model_access_publication_final_live = True
                continue
            wait_seconds()
            if (
                tag == _PUBLISH_CHECK
                and self.entered_live_phase
                and self.permits_publication
                and isinstance(borrow, (
                    NativeProviderRemotePublicationRequest,
                    NativeProviderModelAccessPublicationRequest,
                    NativeConversationTitleRequest,
                    NativeModelSaveRequest, NativeSavedTurnStartRequest,
                    NativeSavedTurnCancellationRequest, NativeGuidanceStopRequest,
                    NativeSavedTurnSettlementRequest,
                    NativeConversationConfirmationRequest, NativeConversationAppendRequest,
                    NativeSavedInputRequest,
                    NativeScheduledSourceLedgerRequest,
                    NativeJobDispatchStatusRequest,
                    NativeUiModelStateRequest,
                    NativeUiPreferencesRequest,
                ))
                and not (
                    isinstance(borrow, NativeUiModelStateRequest)
                    and borrow.method != "write"
                )
                and not self.publication_possible
            ):
                if isinstance(borrow, NativeUiPreferencesRequest):
                    borrow.confirm_publication()
                    self.publication_possible = True
                elif not isinstance(borrow, NativeScheduledSourceLedgerRequest):
                    # Older owner markers may record uncertainty before raising.
                    self.publication_possible = True
                    mark_publication_possible = borrow.mark_publication_possible
                    assert mark_publication_possible is not None
                    mark_publication_possible()
                else:
                    self.publication_possible = True
                # send() checks the current guard again before offering any byte.
                self.send(_PUBLISH_PERMIT, b"", wait_seconds)
                ui_model_state_permit_sent = ui_model_state
                conversation_title_permit_sent = conversation_title_update
                model_access_publication_permit_sent = provider_model_access_publication
            elif tag == _PLAN and self.entered_live_phase:
                plan: (
                    dict[str, Any] | bytes | str | tuple[bytes, int] | NativeMediaFileStat
                    | None | NativeJobDispatchStatusFinal
                )
                conversation_presentation: dict[str, Any] | None = None
                if conversation_get:
                    assert isinstance(borrow, NativeConversationGetRequest)
                    plan, conversation_presentation = (
                        _decode_conversation_get_response(
                            payload,
                            borrow.context.profile_id,
                            presentation_requested=(
                                borrow.receive_presentation is not None
                            ),
                        )
                    )
                elif conversation_list:
                    assert isinstance(borrow, NativeConversationListRequest)
                    plan, conversation_presentation = (
                        _decode_conversation_list_response(
                            payload,
                            borrow.context.profile_id,
                            presentation_requested=(
                                borrow.receive_presentation is not None
                            ),
                        )
                    )
                elif conversation_append:
                    if not self.publication_possible:
                        raise _ProtocolError("native Conversation append permit is missing")
                    plan = _decode_conversation_append(payload, borrow)
                elif isinstance(borrow, NativeSavedReceiptRequest):
                    plan = _decode_saved_receipt(payload)
                elif isinstance(borrow, NativeSavedTurnReadRequest):
                    plan = _decode_saved_turn_read(payload, borrow)
                elif isinstance(borrow, NativeSavedTurnStartRequest):
                    plan = _decode_turn_start(
                        payload, borrow, publication_possible=self.publication_possible,
                    )
                elif turn_cancellation:
                    assert isinstance(borrow, NativeSavedTurnCancellationRequest)
                    plan = _decode_turn_cancellation(payload, borrow)
                elif guidance_stop:
                    assert isinstance(borrow, NativeGuidanceStopRequest)
                    plan = _decode_guidance_stop(
                        payload, borrow,
                        publication_possible=self.publication_possible,
                    )
                elif isinstance(borrow, NativeSavedInputRequest):
                    assert saved_input_digest is not None
                    plan = _decode_saved_input(
                        payload, saved_input_digest,
                        proposed_digest=proposed_saved_input_digest,
                        publication_possible=self.publication_possible,
                    )
                elif isinstance(borrow, NativeSavedTurnSettlementRequest):
                    plan = _decode_turn_settlement(payload, borrow)
                elif isinstance(borrow, NativeScheduledSourceLedgerRequest):
                    plan = _decode_scheduled_source_ledger(payload, borrow.operation)
                elif isinstance(borrow, NativeJobDispatchStatusRequest):
                    plan = _decode_job_dispatch_status(
                        payload, borrow.operation,
                        publication_possible=self.publication_possible,
                    )
                elif isinstance(borrow, NativeConversationConfirmationRequest):
                    plan = _decode_conversation_confirmation(
                        payload, borrow, publication_possible=self.publication_possible,
                    )
                elif isinstance(borrow, NativeModelResolveRequest):
                    plan = _decode_model_resolve(payload, borrow.identifier)
                elif isinstance(borrow, NativeProviderSnapshotRequest):
                    plan = (
                        _decode_provider_snapshot(payload, borrow.context.profile_id, borrow.role)
                        if model_access_projection is None
                        else _decode_model_access_projection(
                            payload, borrow.context.profile_id, model_access_projection,
                        )
                    )
                elif conversation_title_update:
                    assert isinstance(borrow, NativeConversationTitleRequest)
                    if not self.publication_possible:
                        raise _ProtocolError(
                            "native Conversation title result precedes permission",
                        )
                    plan = _decode_owner_result(
                        payload, "native Conversation title owner result is invalid",
                    )
                    if (
                        type(plan) is not dict
                        or set(plan) != {"action", "conversation", "store_revision"}
                        or plan["action"] != "updated"
                        or type(plan["conversation"]) is not dict
                        or type(plan["store_revision"]) is not int
                        or plan["store_revision"] < 1
                        or plan["conversation"].get("id")
                        != borrow.request["conversation_id"].strip()
                        or type(plan["conversation"].get("conversation_revision"))
                        is not int
                        or plan["conversation"]["conversation_revision"]
                        != borrow.request["expected_conversation_revision"] + 1
                    ):
                        raise _ProtocolError(
                            "native Conversation title owner result is invalid",
                        )
                elif provider_remote_publication:
                    if (
                        not self.publication_possible
                        or payload != _PROVIDER_REMOTE_PUBLICATION_RESULT
                    ):
                        raise _ProtocolError(
                            "native Provider publication result is invalid"
                        )
                    plan = {"saved": True}
                elif isinstance(borrow, NativeProviderModelAccessPublicationRequest):
                    if not model_access_publication_final_live:
                        raise _ProtocolError(
                            "native Model Access publication confirmation is missing"
                        )
                    plan = _decode_provider_model_access_publication(payload, borrow)
                elif model_access_effect_validation:
                    if payload != _MODEL_ACCESS_EFFECT_VALIDATION_RESULT:
                        raise _ProtocolError(
                            "native Model Access validation result is invalid"
                        )
                    plan = {"valid": True}
                elif isinstance(borrow, NativeModelSaveRequest):
                    plan = _decode_model_save(payload)
                elif ui_model_state:
                    plan = _decode_owner_result(
                        payload, "native UI Model State owner result is invalid",
                    )
                    if type(plan) is not dict:
                        raise _ProtocolError(
                            "native UI Model State owner result is invalid",
                        )
                elif isinstance(borrow, NativeUiPreferencesRequest):
                    plan = _decode_ui_preferences_result(payload, borrow.request)
                elif isinstance(borrow, NativeUiSettingsViewRequest):
                    plan = _decode_ui_settings_view_result(payload, borrow.role)
                elif isinstance(borrow, NativeMediaInspectRequest):
                    try:
                        plan = payload.decode("utf-8", errors="strict")
                    except UnicodeDecodeError:
                        raise _ProtocolError(
                            "native Media Inspect result is not UTF-8"
                        ) from None
                elif isinstance(borrow, NativeMediaFileReadRequest):
                    plan = _decode_media_file_read(payload)
                elif isinstance(borrow, NativeMediaFileStatRequest):
                    plan = _decode_media_file_stat(payload)
                elif isinstance(borrow, NativeFileListRequest):
                    assert file_list_workspace is not None
                    plan = _decode_file_list(
                        payload, file_list_workspace["workspace_id"], wait_seconds,
                    )
                elif isinstance(borrow, NativeFileSearchRequest):
                    assert file_search_workspace is not None
                    plan = _decode_file_search(
                        payload,
                        borrow.directory,
                        borrow.pattern,
                        file_search_workspace["workspace_id"],
                        wait_seconds,
                    )
                elif isinstance(borrow, NativeFileReadRequest):
                    plan = _decode_file_read(
                        payload, borrow.relative_path, wait_seconds,
                    )
                elif isinstance(borrow, NativeAiRoutingRequest):
                    if borrow.stream_result:
                        plan = _decode_ai_stream_result(payload, borrow)
                    elif borrow.usage_cost:
                        plan = _decode_ai_usage_cost(payload)
                    elif borrow.tool_intents:
                        plan = _decode_ai_tool_intents(payload, borrow)
                    elif borrow.pipeline == "prepare":
                        plan = _decode_ai_pipeline_prepare(payload, borrow)
                    elif borrow.pipeline == "failover":
                        plan = _decode_ai_pipeline_failover(payload)
                    elif (
                        borrow.gateway_result
                        or borrow.reviewer_quote_result
                        or borrow.reviewer_generate_result
                    ):
                        plan = _decode_ai_gateway_result(payload, borrow)
                    elif borrow.gateway_policy:
                        plan = _decode_ai_gateway_policy(payload, borrow)
                    else:
                        plan = _decode_ai_routing(payload)
                else:
                    plan = _decode_plan(payload, self.plan_limit)
                    if isinstance(borrow, NativeSavedCalculatorValidationRequest) and (
                        plan.keys() != {"error"}
                        or (plan["error"] is not None and (
                            type(plan["error"]) is not str
                            or _CALCULATOR_VALIDATION_ERROR.fullmatch(plan["error"]) is None
                        ))
                        or canonical_json(plan) != payload
                    ):
                        raise _ProtocolError("native saved Calculator validation result is invalid")
                    if isinstance(borrow, NativeSavedCalculatorEvaluationRequest) and (
                        plan.keys() != {"result", "is_error", "widget"}
                        or type(plan["result"]) is not str
                        or type(plan["is_error"]) is not bool
                        or plan["widget"] is not None
                    ):
                        raise _ProtocolError("native saved Calculator tool result is invalid")
                    if (
                        isinstance(borrow, NativeConversationCompleteRequest)
                        and canonical_json(plan) != payload
                    ):
                        raise _ProtocolError("native Conversation result is not canonical")
                    if isinstance(borrow, NativeWorkflowMessagesRequest) and (
                        plan.keys() != {"messages"}
                        or not isinstance(plan["messages"], list)
                        or canonical_json(plan) != payload
                    ):
                        raise _ProtocolError("native Workflow messages result is invalid")
                    if (
                        isinstance(borrow, NativeShellPolicyRequest)
                        and canonical_json(plan) != payload
                    ):
                        raise _ProtocolError("native Shell policy result is not canonical")
                    if (
                        isinstance(borrow, NativeMcpGatewayRequest)
                        and canonical_json(plan) != payload
                    ):
                        raise _ProtocolError(
                            "native MCP Gateway result is not canonical"
                        )
                wait_seconds()
                self.terminal = True
                if conversation_presentation is not None:
                    assert isinstance(
                        borrow, (NativeConversationGetRequest, NativeConversationListRequest),
                    )
                    callback = borrow.receive_presentation
                    assert callback is not None and type(plan) is dict
                    callback(plan, conversation_presentation)
                return plan
            elif (
                tag == _INAPPLICABLE
                and not isinstance(borrow, (
                    NativeConversationCompleteRequest, NativeSavedInputRequest,
                    NativeWorkflowMessagesRequest,
                    NativeShellPolicyRequest,
                    NativeMcpGatewayRequest,
                    NativeMediaInspectRequest,
                    _NativeMediaFileRequest,
                    NativeFileListRequest,
                    NativeFileSearchRequest,
                    NativeFileReadRequest,
                    NativeScheduledSourceLedgerRequest,
                    NativeJobDispatchStatusRequest,
                    NativeUiSettingsViewRequest,
                    NativeSavedCalculatorEvaluationRequest,
                    NativeSavedCalculatorValidationRequest,
                ))
                and not self.entered_live_phase
                and (not self.requires_body_ready or body_input is not None)
            ):
                self.terminal = True
                raise NativeProviderPrepareUnavailable("native Provider is unavailable")
            else:
                raise _ProtocolError("native Provider frame is out of order")


def _launcher_deadline(
    launcher: _Launcher, borrow: _NativeBorrow | NativeSavedLocalChatRequest,
) -> tuple[int, Callable[[], float]]:
    numerator, denominator = borrow.deadline_monotonic.as_integer_ratio()
    deadline_ns = numerator * _NANOS_PER_SECOND // denominator
    if not 0 < deadline_ns <= _U64_MAX:
        raise _ProtocolError("native Provider preparation deadline is invalid")

    def wait_seconds() -> float:
        if isinstance(borrow, NativeSavedCalculatorRequest):
            cancelled = getattr(borrow.cancellation_requested, "is_set", None)
            if callable(cancelled) and cancelled():
                raise PermissionError("native saved Calculator was cancelled")
        try:
            borrow.assert_current()
        except NativeJobDispatchStatusLegacyCodec:
            if isinstance(borrow, NativeJobDispatchStatusRequest):
                raise _ProtocolError("native Broker status live guard failed") from None
            raise
        launcher.assert_parent()
        remaining = deadline_ns - time.monotonic_ns()
        if remaining <= 0:
            raise TimeoutError("native Provider preparation deadline elapsed")
        return min(_POLL_SECONDS, remaining / _NANOS_PER_SECOND)

    return deadline_ns, wait_seconds


def _launcher_saved_calculator_post_permit_wait(
    launcher: _Launcher,
    borrow: NativeSavedCalculatorRequest,
    deadline_ns: int,
) -> Callable[[], float]:
    """Wait on only local cancellation, Launcher identity and deadline facts."""

    def wait_seconds() -> float:
        if borrow.cancellation_requested.is_set():
            raise PermissionError("native saved Calculator was cancelled")
        launcher.assert_parent()
        remaining = deadline_ns - time.monotonic_ns()
        if remaining <= 0:
            raise TimeoutError("native saved Calculator deadline elapsed")
        return min(_POLL_SECONDS, remaining / _NANOS_PER_SECOND)

    return wait_seconds


@contextmanager
def _connect_launcher(
    launcher: _Launcher, wait_seconds: Callable[[], float],
) -> Iterator[socket.socket]:
    launcher.assert_start()
    with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as connection:
        connection.settimeout(wait_seconds())
        try:
            connection.connect(launcher.address)
        except OSError:
            raise _ProtocolError(_CONNECTION_ERROR) from None
        _authenticate(connection, launcher)
        yield connection


def _invoke_saved_local_chat(
    launcher: _Launcher,
    borrow: NativeSavedLocalChatRequest,
    *,
    project_response: bool,
) -> bytes | dict[str, Any]:
    try:
        result = _exchange_saved_local_chat(
            launcher, borrow, project_response=project_response,
        )
    except NativeProviderPrepareUnavailable:
        # Borrowed callbacks cannot authorize fallback for this exchange.
        raise NativeSavedLocalChatFailure("unavailable") from None
    if result is None:
        raise NativeProviderPrepareUnavailable("native saved local chat unavailable")
    return result


def _exchange_saved_local_chat(
    launcher: _Launcher,
    borrow: NativeSavedLocalChatRequest,
    *,
    project_response: bool,
) -> bytes | dict[str, Any] | None:
    deadline_ns, wait_seconds = _launcher_deadline(launcher, borrow)
    wait_seconds()
    start = _start_payload(
        borrow, deadline_ns, project_local_chat_response=project_response,
    )
    with _connect_launcher(launcher, wait_seconds) as connection:
        exchange = _Exchange(
            connection,
            SAVED_LOCAL_CHAT_MAX_RESULT_BYTES,
            permits_publication=False,
            conversation_mutation=False,
            requires_body_ready=True,
            permits_dispatch=True,
            accepts_projected_local_chat=project_response,
            compiles_local_chat_request=borrow.compile_request,
            compiles_local_chat_policy=borrow.compile_policy,
        )
        try:
            return exchange.run_saved_local_chat(borrow, start, wait_seconds)
        except Exception as error:
            if (exchange.started or exchange.partial_write) and not exchange.terminal:
                try:
                    exchange.cancel_and_confirm()
                except _ProtocolError:
                    if exchange.dispatch_possible:
                        raise NativeSavedLocalChatDispatchUnconfirmed(
                            "native saved local chat dispatch could not be confirmed",
                        ) from None
                    raise
            if isinstance(error, OSError) and not isinstance(
                error, (PermissionError, TimeoutError),
            ):
                raise _ProtocolError(_CONNECTION_ERROR) from None
            raise


def _invoke_ai_route(
    launcher: _Launcher,
    borrow: NativeAiRoutingRequest,
    *,
    stream_result: bool,
    usage_cost: bool = False,
    tool_intents: bool = False,
    pipeline: bool = False,
    gateway_result: bool = False,
    gateway_policy: bool = False,
    quote_result: bool = False,
    reviewer_quote_result: bool = False,
    reviewer_generate_result: bool = False,
) -> dict[str, Any]:
    if (
        borrow.stream_result is not stream_result
        or borrow.usage_cost is not usage_cost
        or borrow.tool_intents is not tool_intents
        or (borrow.pipeline is not None) is not pipeline
        or borrow.gateway_result is not gateway_result
        or borrow.gateway_policy is not gateway_policy
        or borrow.reviewer_quote_result is not reviewer_quote_result
        or borrow.reviewer_generate_result is not reviewer_generate_result
        or (gateway_result and (borrow.role in _AI_GATEWAY_QUOTE_ROLES) != quote_result)
    ):
        raise NativeAiRoutingFailure("invalid")
    return _invoke(launcher, borrow, operation="ai_route")


def _media_inspect_input(
    borrow: NativeMediaInspectRequest,
    wait_seconds: Callable[[], float],
) -> bytes:
    """Check the caller's immutable UTF-8 bytes without rebuilding its JSON."""
    wait_seconds()
    body = borrow.input
    if (
        type(borrow.phase) is not str
        or borrow.phase not in _MEDIA_INSPECT_INPUT_LIMITS
        or type(body) is not bytes
        or not 0 < len(body) <= _MEDIA_INSPECT_INPUT_LIMITS[borrow.phase]
    ):
        raise _ProtocolError("native Media Inspect phase or input size is invalid")
    # Validate incrementally so a large borrowed JSON document does not need
    # another full-sized text allocation merely to prove that it is UTF-8.
    decoder = codecs.getincrementaldecoder("utf-8")(errors="strict")
    view = memoryview(body)
    chunk_bytes = 64 * 1024
    for offset in range(0, len(view), chunk_bytes):
        wait_seconds()
        try:
            decoder.decode(
                view[offset:offset + chunk_bytes],
                final=offset + chunk_bytes >= len(view),
            )
        except UnicodeDecodeError:
            raise _ProtocolError("native Media Inspect input is not UTF-8") from None
    wait_seconds()
    return body


def _media_file_input(borrow: _NativeMediaFileRequest) -> bytes:
    path = borrow.relative_path
    if (
        type(path) is not str
        or not 0 < len(path) <= _MEDIA_FILE_PATH_LIMIT
        or "\\" in path or "\x00" in path
        or any(part in ("", ".", "..") for part in path.split("/"))
    ):
        raise _ProtocolError("native Media File path is invalid")
    try:
        body = path.encode("utf-8", errors="strict")
    except UnicodeEncodeError:
        raise _ProtocolError("native Media File path is not UTF-8") from None
    if len(body) > _MEDIA_FILE_PATH_LIMIT:
        raise _ProtocolError("native Media File path length is invalid")
    return body


def _file_list_input(borrow: NativeFileListRequest) -> bytes:
    directory = borrow.directory
    if (
        type(directory) is not str
        or not 0 < len(directory) <= _FILE_LIST_DIRECTORY_CHARACTERS
        or type(borrow.recursive) is not bool
    ):
        raise _ProtocolError("native File list directory is invalid")
    try:
        body = os.fsencode(directory)
    except UnicodeEncodeError:
        raise _ProtocolError("native File list directory cannot be encoded") from None
    if not 0 < len(body) <= _FILE_LIST_DIRECTORY_BYTES or b"\0" in body:
        raise _ProtocolError("native File list directory length is invalid")
    if body != b".":
        parts = body.split(b"/")
        if body.startswith(b"/") or any(
            part in (b"", b".", b"..") for part in parts
        ):
            raise _ProtocolError("native File list directory is not canonical")
    return body


def _file_read_input(borrow: NativeFileReadRequest) -> bytes:
    path = borrow.relative_path
    if (
        type(path) is not str
        or not 0 < len(path) <= _FILE_READ_PATH_CHARACTERS
    ):
        raise _ProtocolError("native File read path is invalid")
    try:
        body = os.fsencode(path)
    except UnicodeEncodeError:
        raise _ProtocolError("native File read path cannot be encoded") from None
    if not 0 < len(body) <= _FILE_READ_PATH_BYTES or b"\0" in body:
        raise _ProtocolError("native File read path length is invalid")
    if body != b".":
        parts = body.split(b"/")
        if body.startswith(b"/") or any(
            part in (b"", b".", b"..") for part in parts
        ):
            raise _ProtocolError("native File read path is not canonical")
    return body


def _file_search_input(borrow: NativeFileSearchRequest) -> bytes:
    directory = borrow.directory
    pattern = borrow.pattern
    if (
        type(directory) is not str
        or not 0 < len(directory) <= _FILE_SEARCH_DIRECTORY_CHARACTERS
        or type(pattern) is not str
        or not 0 < len(pattern) <= _FILE_SEARCH_PATTERN_CHARACTERS
    ):
        raise _ProtocolError("native File search directory or pattern is invalid")
    try:
        directory_bytes = os.fsencode(directory)
    except UnicodeEncodeError:
        raise _ProtocolError("native File search directory cannot be encoded") from None
    if (
        not 0 < len(directory_bytes) <= _FILE_SEARCH_DIRECTORY_BYTES
        or b"\0" in directory_bytes
    ):
        raise _ProtocolError("native File search directory length is invalid")
    if directory_bytes != b".":
        parts = directory_bytes.split(b"/")
        if directory_bytes.startswith(b"/") or any(
            part in (b"", b".", b"..") for part in parts
        ):
            raise _ProtocolError("native File search directory is not canonical")
    try:
        pattern_bytes = pattern.encode("utf-8", errors="strict")
    except UnicodeEncodeError:
        raise _ProtocolError("native File search pattern is not UTF-8") from None
    if not 0 < len(pattern_bytes) <= _FILE_SEARCH_PATTERN_BYTES:
        raise _ProtocolError("native File search pattern length is invalid")
    body = (
        len(directory_bytes).to_bytes(4, "big") + directory_bytes + pattern_bytes
    )
    if len(body) > _FILE_SEARCH_INPUT_LIMIT:
        raise _ProtocolError("native File search input length is invalid")
    return body


def _decode_file_list(
    payload: bytes,
    workspace_id: str,
    wait_seconds: Callable[[], float],
) -> dict[str, Any]:
    invalid = "native File list result is invalid"
    if (
        type(payload) is not bytes
        or not 4 <= len(payload) <= _FILE_LIST_RESULT_LIMIT
        or not _matches(_WORKSPACE_ID, workspace_id)
    ):
        raise _ProtocolError(invalid)
    count = int.from_bytes(payload[:4], "big")
    if count > _FILE_LIST_ITEM_LIMIT:
        raise _ProtocolError("native File list item count is invalid")
    offset = 4
    items: list[dict[str, Any]] = []
    previous_path: str | None = None
    for _ in range(count):
        wait_seconds()
        if offset + _FILE_LIST_PATH_LENGTH_BYTES > len(payload):
            raise _ProtocolError(invalid)
        path_length = int.from_bytes(
            payload[offset:offset + _FILE_LIST_PATH_LENGTH_BYTES], "big",
        )
        offset += _FILE_LIST_PATH_LENGTH_BYTES
        path_end = offset + path_length
        entry_end = path_end + _FILE_LIST_ENTRY_TRAILER_BYTES
        if path_length == 0 or entry_end > len(payload):
            raise _ProtocolError(invalid)
        raw_path = payload[offset:path_end]
        if raw_path.startswith(b"/") or b"\0" in raw_path or any(
            part in (b"", b".", b"..") for part in raw_path.split(b"/")
        ):
            raise _ProtocolError("native File list path is not a relative subpath")
        path = os.fsdecode(raw_path)
        if previous_path is not None and path < previous_path:
            raise _ProtocolError("native File list paths are out of order")
        kind = payload[path_end]
        if kind not in (0, 1, 2):
            raise _ProtocolError("native File list entry kind is invalid")
        size = int.from_bytes(payload[path_end + 1:entry_end], "big", signed=True)
        name = path.rsplit("/", 1)[-1]
        items.append({
            "path": path,
            "name": name,
            "is_file": kind == 1,
            "is_dir": kind == 2,
            "size": size,
        })
        previous_path = path
        offset = entry_end
    if offset != len(payload):
        raise _ProtocolError("native File list result has trailing bytes")
    wait_seconds()
    return {"workspace_id": workspace_id, "items": items}


def _decode_file_search(
    payload: bytes,
    directory: str,
    pattern: str,
    workspace_id: str,
    wait_seconds: Callable[[], float],
) -> dict[str, Any]:
    invalid = "native File search result is invalid"
    if (
        type(payload) is not bytes
        or not 1 <= len(payload) <= _FILE_SEARCH_RESULT_LIMIT
        or not _matches(_WORKSPACE_ID, workspace_id)
    ):
        raise _ProtocolError(invalid)
    status = payload[0]
    if status == 0:
        if len(payload) < 5:
            raise _ProtocolError(invalid)
        count = int.from_bytes(payload[1:5], "big")
        if count > _FILE_SEARCH_ITEM_LIMIT:
            raise _ProtocolError("native File search match count is invalid")
        offset = 5
        matches: list[str] = []
        previous_path: str | None = None
        prefix = "" if directory == "." else directory + "/"
        for _ in range(count):
            wait_seconds()
            if offset + _FILE_SEARCH_PATH_LENGTH_BYTES > len(payload):
                raise _ProtocolError(invalid)
            path_length = int.from_bytes(
                payload[offset:offset + _FILE_SEARCH_PATH_LENGTH_BYTES], "big",
            )
            offset += _FILE_SEARCH_PATH_LENGTH_BYTES
            path_end = offset + path_length
            if path_length == 0 or path_end > len(payload):
                raise _ProtocolError(invalid)
            raw_path = payload[offset:path_end]
            if raw_path.startswith(b"/") or b"\0" in raw_path or any(
                part in (b"", b".", b"..") for part in raw_path.split(b"/")
            ):
                raise _ProtocolError(
                    "native File search path is not a relative subpath",
                )
            path = os.fsdecode(raw_path)
            if prefix and not path.startswith(prefix):
                raise _ProtocolError("native File search path is outside its directory")
            if previous_path is not None and path < previous_path:
                raise _ProtocolError("native File search paths are out of order")
            matches.append(path)
            previous_path = path
            offset = path_end
        if offset != len(payload):
            raise _ProtocolError("native File search result has trailing bytes")
        wait_seconds()
        return {"workspace_id": workspace_id, "pattern": pattern, "matches": matches}
    if status == 1:
        raise _decode_file_errno(payload, directory, wait_seconds, invalid)
    if status == 2 and len(payload) == 1:
        wait_seconds()
        raise _FilePhysicalError(
            NotADirectoryError("workspace path is not a directory"),
        )
    raise _ProtocolError(invalid)


def _decode_file_errno(
    payload: bytes,
    relative: str,
    wait_seconds: Callable[[], float],
    invalid: str,
) -> _FilePhysicalError:
    if len(payload) != 9:
        raise _ProtocolError(invalid)
    error_number = int.from_bytes(payload[1:5], "big")
    component_index = int.from_bytes(payload[5:9], "big")
    parts = relative.split("/")
    if (
        not 0 < error_number <= (1 << 31) - 1
        or (component_index != 0xFFFFFFFF and component_index >= len(parts))
    ):
        raise _ProtocolError(invalid)
    wait_seconds()
    message = os.strerror(error_number)
    if component_index == 0xFFFFFFFF:
        return _FilePhysicalError(OSError(error_number, message))
    return _FilePhysicalError(OSError(error_number, message, parts[component_index]))


def _decode_file_read(
    payload: bytes,
    relative_path: str,
    wait_seconds: Callable[[], float],
) -> tuple[bytes, int]:
    invalid = "native File read result is invalid"
    if type(payload) is not bytes or not 1 <= len(payload) <= _FILE_READ_RESULT_LIMIT:
        raise _ProtocolError(invalid)
    status = payload[0]
    if status == 0:
        if len(payload) < 9:
            raise _ProtocolError(invalid)
        initial_size = int.from_bytes(payload[1:9], "big")
        body = payload[9:]
        if initial_size > _FILE_READ_LIMIT or len(body) > _FILE_READ_LIMIT:
            raise _ProtocolError("native File read size is invalid")
        return body, initial_size
    if status == 1:
        raise _decode_file_errno(payload, relative_path, wait_seconds, invalid)
    if status == 2 and len(payload) == 1:
        wait_seconds()
        raise PermissionError("workspace path is not a regular file")
    if status == 3 and len(payload) == 1:
        wait_seconds()
        raise ValueError("file exceeds requested read budget")
    raise _ProtocolError(invalid)


def _decode_media_file_read(payload: bytes) -> tuple[bytes, int]:
    if not _MEDIA_FILE_SIZE_BYTES <= len(payload) <= _MEDIA_FILE_SIZE_BYTES + _MEDIA_FILE_READ_LIMIT:
        raise _ProtocolError("native Media File result length is invalid")
    size = int.from_bytes(payload[:_MEDIA_FILE_SIZE_BYTES], "big")
    if size > _MEDIA_FILE_READ_LIMIT:
        raise _ProtocolError("native Media File size is invalid")
    return payload[_MEDIA_FILE_SIZE_BYTES:], size


def _decode_media_file_stat(payload: bytes) -> NativeMediaFileStat:
    if len(payload) != _MEDIA_FILE_STAT_BYTES or payload[0] not in (0, 1, 2):
        raise _ProtocolError("native Media File stat result is invalid")
    return NativeMediaFileStat(
        kind=payload[0], size=int.from_bytes(payload[1:9], "big"),
        modified_ns=int.from_bytes(payload[9:], "big", signed=True),
    )


@overload
def _invoke(
    launcher: _Launcher,
    borrow: NativeJobDispatchStatusRequest,
    *,
    operation: Literal["job_dispatch_status"],
) -> bytes | None | NativeJobDispatchStatusFinal: ...


@overload
def _invoke(
    launcher: _Launcher,
    borrow: NativeSavedCalculatorEvaluationRequest | NativeSavedCalculatorValidationRequest,
    *,
    operation: Literal["saved_calculator"],
) -> dict[str, Any]: ...


@overload
def _invoke(
    launcher: _Launcher,
    borrow: NativeSavedCalculatorRequest,
    *,
    operation: Literal["saved_calculator"],
) -> NativeSavedCalculatorResult: ...


@overload
def _invoke(
    launcher: _Launcher,
    borrow: NativeUiPreferencesRequest,
    *,
    operation: Literal["ui_preferences"],
) -> Mapping[str, Any]: ...


@overload
def _invoke(
    launcher: _Launcher,
    borrow: NativeGuidanceStopRequest,
    *,
    operation: Literal["guidance_stop"],
) -> dict[str, Any] | None: ...


@overload
def _invoke(
    launcher: _Launcher,
    borrow: NativeMediaInspectRequest,
    *,
    operation: Literal["media_inspect"],
) -> str: ...


@overload
def _invoke(
    launcher: _Launcher,
    borrow: NativeMediaFileReadRequest,
    *,
    operation: Literal["media_inspect"],
) -> tuple[bytes, int]: ...


@overload
def _invoke(
    launcher: _Launcher,
    borrow: NativeMediaFileStatRequest,
    *,
    operation: Literal["media_inspect"],
) -> NativeMediaFileStat: ...


@overload
def _invoke(
    launcher: _Launcher,
    borrow: NativeFileListRequest,
    *,
    operation: Literal["file_list"],
) -> dict[str, Any]: ...


@overload
def _invoke(
    launcher: _Launcher,
    borrow: NativeFileSearchRequest,
    *,
    operation: Literal["file_search"],
) -> dict[str, Any]: ...


@overload
def _invoke(
    launcher: _Launcher,
    borrow: NativeFileReadRequest,
    *,
    operation: Literal["file_read"],
) -> tuple[bytes, int]: ...


@overload
def _invoke(
    launcher: _Launcher,
    borrow: _NativeBorrow,
    *,
    operation: _NativeOperation,
) -> dict[str, Any]: ...


@overload
def _invoke(
    launcher: _Launcher,
    borrow: NativeSavedTurnReadRequest,
    *,
    operation: Literal["turn_read"],
) -> dict[str, Any] | None: ...


def _invoke(
    launcher: _Launcher,
    borrow: _NativeBorrow,
    *,
    operation: _NativeOperation | Literal["turn_read", "job_dispatch_status"],
) -> (
    dict[str, Any] | bytes | str | tuple[bytes, int] | NativeMediaFileStat
    | None | NativeJobDispatchStatusFinal | NativeSavedCalculatorResult
):
    conversation_title_update = isinstance(borrow, NativeConversationTitleRequest)
    model_settings = isinstance(borrow, NativeModelSettingsRequest)
    provider_remote_publication = isinstance(
        borrow, NativeProviderRemotePublicationRequest,
    )
    provider_model_access_publication = isinstance(
        borrow, NativeProviderModelAccessPublicationRequest,
    )
    model_access_effect_validation = isinstance(
        borrow, NativeModelAccessEffectValidationRequest,
    )
    provider_snapshot = isinstance(borrow, NativeProviderSnapshotRequest)
    model_access_projection = (
        isinstance(borrow, NativeProviderSnapshotRequest)
        and borrow.model_access_projection is not None
    )
    model_save = isinstance(borrow, NativeModelSaveRequest)
    ui_model_state = isinstance(borrow, NativeUiModelStateRequest)
    ui_model_state_write = (
        isinstance(borrow, NativeUiModelStateRequest) and borrow.method == "write"
    )
    ui_preferences_write = isinstance(borrow, NativeUiPreferencesRequest)
    conversation_get = isinstance(borrow, NativeConversationGetRequest)
    conversation_list = isinstance(borrow, NativeConversationListRequest)
    conversation_append = isinstance(borrow, NativeConversationAppendRequest)
    saved_receipt = isinstance(borrow, NativeSavedReceiptRequest)
    turn_read = isinstance(borrow, NativeSavedTurnReadRequest)
    turn_start = isinstance(borrow, NativeSavedTurnStartRequest)
    turn_cancellation = isinstance(borrow, NativeSavedTurnCancellationRequest)
    guidance_stop = isinstance(borrow, NativeGuidanceStopRequest)
    saved_input = isinstance(borrow, NativeSavedInputRequest)
    saved_input_bind = (
        isinstance(borrow, NativeSavedInputRequest) and borrow.accepted is not None
    )
    saved_orchestration = isinstance(borrow, NativeSavedOrchestrationRequest)
    application_presentation = isinstance(borrow, NativeApplicationPresentationRequest)
    ui_settings_view = isinstance(borrow, NativeUiSettingsViewRequest)
    conversation_complete = isinstance(borrow, NativeConversationCompleteRequest)
    workflow_messages = isinstance(borrow, NativeWorkflowMessagesRequest)
    shell_policy = isinstance(borrow, NativeShellPolicyRequest)
    mcp_gateway = isinstance(borrow, NativeMcpGatewayRequest)
    media_inspect = isinstance(borrow, (NativeMediaInspectRequest, _NativeMediaFileRequest))
    file_list = isinstance(borrow, NativeFileListRequest)
    file_search = isinstance(borrow, NativeFileSearchRequest)
    file_read = isinstance(borrow, NativeFileReadRequest)
    scheduled_source_ledger = isinstance(borrow, NativeScheduledSourceLedgerRequest)
    ledger_write = (
        isinstance(borrow, NativeScheduledSourceLedgerRequest)
        and borrow.operation in _SCHEDULED_SOURCE_LEDGER_WRITES
    )
    job_dispatch_status = isinstance(borrow, NativeJobDispatchStatusRequest)
    job_dispatch_status_settle = (
        isinstance(borrow, NativeJobDispatchStatusRequest)
        and borrow.operation == "settle"
    )
    saved_calculator = isinstance(borrow, NativeSavedCalculatorRequest)
    calculator_evaluation = isinstance(borrow, NativeSavedCalculatorEvaluationRequest)
    calculator_validation = isinstance(borrow, NativeSavedCalculatorValidationRequest)
    calculator_read_only = calculator_evaluation or calculator_validation
    calculator_settlement = saved_calculator and not calculator_read_only
    turn_settlement = isinstance(borrow, NativeSavedTurnSettlementRequest)
    conversation_confirmation = isinstance(borrow, NativeConversationConfirmationRequest)
    model_resolve = isinstance(borrow, NativeModelResolveRequest)
    ai_routing = isinstance(borrow, NativeAiRoutingRequest)
    if (
        conversation_title_update != (operation == "conversation_title_update")
        or model_settings != (operation == "model_list")
        or provider_remote_publication != (operation == "provider_remote_publication")
        or provider_model_access_publication != (
            operation == "provider_model_access_publication"
        )
        or model_access_effect_validation != (
            operation == "model_access_effect_validation"
        )
        or provider_snapshot != (operation == "provider_snapshot")
        or model_save != (operation == "model_save")
        or ui_model_state != (operation == "ui_model_state")
        or ui_preferences_write != (operation == "ui_preferences")
        or conversation_get != (operation == "conversation_get")
        or conversation_list != (operation == "conversation_list")
        or conversation_append != (operation == "conversation_append")
        or saved_receipt != (operation == "conversation_receipt")
        or turn_read != (operation == "turn_read")
        or turn_start != (operation == "turn_start")
        or turn_cancellation != (operation == "turn_cancellation")
        or guidance_stop != (operation == "guidance_stop")
        or saved_input != (operation == "saved_input")
        or saved_orchestration != (operation == "saved_orchestration")
        or application_presentation != (operation == "application_presentation")
        or ui_settings_view != (operation == "ui_settings_view")
        or conversation_complete != (operation == "conversation_complete")
        or workflow_messages != (operation == "workflow_messages")
        or shell_policy != (operation == "shell_policy")
        or mcp_gateway != (operation == "mcp_gateway")
        or media_inspect != (operation == "media_inspect")
        or file_list != (operation == "file_list")
        or file_search != (operation == "file_search")
        or file_read != (operation == "file_read")
        or scheduled_source_ledger != (operation == "scheduled_source_ledger")
        or job_dispatch_status != (operation == "job_dispatch_status")
        or saved_calculator != (operation == "saved_calculator")
        or turn_settlement != (operation == "turn_settlement")
        or conversation_confirmation != (operation == "conversation_confirmation")
        or model_resolve != (operation == "model_resolve")
        or ai_routing != (operation == "ai_route")
    ):
        raise _ProtocolError("native Registry request role is invalid")

    deadline_ns, wait_seconds = _launcher_deadline(launcher, borrow)
    body_input = None
    public_prepare = False
    file_list_workspace: dict[str, Any] | None = None
    file_search_workspace: dict[str, Any] | None = None
    file_read_workspace: dict[str, Any] | None = None
    saved_messages = (
        isinstance(borrow, NativeSavedOrchestrationRequest)
        and isinstance(borrow.input, Mapping)
        and borrow.input.keys() == {"messages"}
    )
    if (
        isinstance(borrow, NativeProviderPrepareBorrow)
        and borrow.public_request_digest is not None
    ):
        public_prepare = True
        wait_seconds()
        body_input = _provider_public_prepare_input(borrow)
    elif isinstance(borrow, NativeConversationTitleRequest):
        wait_seconds()
        body_input = _conversation_title_input(borrow)
    elif isinstance(borrow, NativeProviderRemotePublicationRequest):
        wait_seconds()
        body_input = _provider_remote_publication_input(borrow)
    elif isinstance(borrow, NativeProviderModelAccessPublicationRequest):
        wait_seconds()
        body_input = _provider_model_access_publication_input(borrow)
    elif isinstance(borrow, NativeModelAccessEffectValidationRequest):
        wait_seconds()
        body_input = _model_access_effect_validation_input(borrow)
    elif ai_routing:
        wait_seconds()
        body_input = _ai_routing_input(borrow)
    elif (
        isinstance(borrow, NativeProviderSnapshotRequest)
        and borrow.model_access_projection is not None
    ):
        wait_seconds()
        body_input = _model_access_projection_input(borrow.model_access_projection)
    elif isinstance(borrow, NativeUiSettingsViewRequest):
        wait_seconds()
        body_input = _ui_settings_view_input(borrow)
    elif isinstance(borrow, NativeApplicationPresentationRequest):
        wait_seconds()
        body_input = canonical_json(dict(borrow.input))
        if len(body_input) > _APPLICATION_PRESENTATION_INPUT_LIMIT:
            raise _ProtocolError("native Application presentation input exceeds IPC limit")
    elif isinstance(borrow, NativeConversationCompleteRequest):
        wait_seconds()
        if not isinstance(borrow.input, Mapping):
            raise _ProtocolError("native Conversation input must be an object")
        body_input = canonical_json(dict(borrow.input))
        if len(body_input) > _CONVERSATION_COMPLETE_INPUT_LIMITS.get(borrow.phase, 0):
            raise _ProtocolError("native Conversation phase or input size is invalid")
    elif isinstance(borrow, NativeWorkflowMessagesRequest):
        wait_seconds()
        body_input = canonical_json(dict(borrow.input))
        if len(body_input) > _WORKFLOW_MESSAGES_LIMIT:
            raise _ProtocolError("native Workflow messages input exceeds IPC limit")
    elif isinstance(borrow, NativeShellPolicyRequest):
        wait_seconds()
        if not isinstance(borrow.input, Mapping):
            raise _ProtocolError("native Shell policy input must be an object")
        body_input = canonical_json(dict(borrow.input))
        if len(body_input) > _SHELL_POLICY_LIMIT:
            raise _ProtocolError("native Shell policy input exceeds IPC limit")
    elif isinstance(borrow, NativeMcpGatewayRequest):
        wait_seconds()
        if (
            type(borrow.phase) is not str
            or borrow.phase not in _MCP_GATEWAY_INPUT_LIMITS
            or not isinstance(borrow.input, Mapping)
        ):
            raise _ProtocolError("native MCP Gateway phase or input is invalid")
        body_input = canonical_json(dict(borrow.input))
        if len(body_input) > _MCP_GATEWAY_INPUT_LIMITS[borrow.phase]:
            raise _ProtocolError("native MCP Gateway input exceeds IPC limit")
    elif isinstance(borrow, NativeMediaInspectRequest):
        body_input = _media_inspect_input(borrow, wait_seconds)
    elif isinstance(borrow, _NativeMediaFileRequest):
        wait_seconds()
        body_input = _media_file_input(borrow)
    elif isinstance(borrow, NativeFileListRequest):
        wait_seconds()
        body_input = _file_list_input(borrow)
        file_list_workspace = _workspace_binding_start(
            borrow.workspace, operation="File list",
        )
    elif isinstance(borrow, NativeFileSearchRequest):
        wait_seconds()
        body_input = _file_search_input(borrow)
        file_search_workspace = _workspace_binding_start(
            borrow.workspace, operation="File search",
        )
    elif isinstance(borrow, NativeFileReadRequest):
        wait_seconds()
        body_input = _file_read_input(borrow)
        file_read_workspace = _workspace_binding_start(
            borrow.workspace, operation="File read",
        )
    elif saved_messages:
        wait_seconds()
        body_input = _saved_orchestration_input(borrow)
    elif isinstance(borrow, NativeScheduledSourceLedgerRequest):
        wait_seconds()
        body_input = canonical_json(dict(borrow.input))
        if len(body_input) > _SCHEDULED_SOURCE_LEDGER_INPUT_LIMIT:
            raise ValueError("native Calendar source ledger input exceeds IPC limit")
    elif isinstance(borrow, NativeJobDispatchStatusRequest):
        wait_seconds()
        body_input = _job_dispatch_status_input(borrow)
    elif isinstance(borrow, NativeSavedCalculatorRequest):
        wait_seconds()
        if calculator_validation:
            if borrow.input.keys() != {"expression"}:
                raise NativeSavedCalculatorFailure("invalid")
            expression = borrow.input["expression"]
            if (
                type(expression) is not str
                or not 0 < len(expression) <= _CALCULATOR_EXPRESSION_LIMIT
                or not expression.isascii()
            ):
                raise ValueError("Calculator expression must be bounded ASCII text")
            body_input = expression.encode("ascii")
        elif calculator_evaluation:
            body_input = canonical_json(dict(borrow.input))
        else:
            body_input = _saved_calculator_input(borrow)
    prepared_start = None
    if saved_calculator:
        assert isinstance(borrow, NativeSavedCalculatorRequest)
        assert isinstance(body_input, bytes)
        prepared_start = _start_payload(
            borrow, deadline_ns, body_input_bytes=len(body_input),
        )
    elif ui_preferences_write:
        wait_seconds()
        prepared_start = _start_payload(borrow, deadline_ns)
    with _connect_launcher(launcher, wait_seconds) as connection:
        if saved_messages:
            plan_limit = _SAVED_MESSAGES_LIMIT
        elif saved_orchestration or conversation_complete or saved_input:
            plan_limit = MAX_CANONICAL_JSON_BYTES
        elif workflow_messages:
            plan_limit = _WORKFLOW_MESSAGES_LIMIT
        elif shell_policy:
            plan_limit = _SHELL_POLICY_LIMIT
        elif mcp_gateway:
            plan_limit = _MCP_GATEWAY_REPLY_LIMIT
        elif isinstance(borrow, NativeMediaFileReadRequest):
            plan_limit = _MEDIA_FILE_READ_LIMIT + _MEDIA_FILE_SIZE_BYTES
        elif isinstance(borrow, NativeMediaFileStatRequest):
            plan_limit = _MEDIA_FILE_STAT_BYTES
        elif file_read:
            plan_limit = _FILE_READ_RESULT_LIMIT
        elif file_search:
            plan_limit = _FILE_SEARCH_RESULT_LIMIT
        elif file_list:
            plan_limit = _FILE_LIST_RESULT_LIMIT
        elif media_inspect:
            plan_limit = _MEDIA_INSPECT_REPLY_LIMIT
        elif scheduled_source_ledger:
            plan_limit = _SCHEDULED_SOURCE_LEDGER_REPLY_LIMIT
        elif job_dispatch_status:
            plan_limit = _JOB_DISPATCH_STATUS_REPLY_LIMIT
        elif provider_remote_publication:
            plan_limit = len(_PROVIDER_REMOTE_PUBLICATION_RESULT)
        elif provider_model_access_publication:
            plan_limit = _PROVIDER_MODEL_ACCESS_PUBLICATION_LIMIT
        elif model_access_effect_validation:
            plan_limit = len(_MODEL_ACCESS_EFFECT_VALIDATION_RESULT)
        elif calculator_validation:
            plan_limit = _CALCULATOR_VALIDATION_REPLY_LIMIT
        elif saved_calculator:
            plan_limit = _SAVED_CALCULATOR_REPLY_LIMIT
        elif turn_start:
            plan_limit = _TURN_START_RESULT_LIMIT
        elif turn_cancellation or guidance_stop:
            plan_limit = _OWNER_RESULT_LIMIT
        elif ui_model_state:
            plan_limit = _OWNER_RESULT_LIMIT
        elif ui_preferences_write:
            plan_limit = _UI_PREFERENCES_RESULT_LIMIT
        elif ui_settings_view:
            plan_limit = _UI_SETTINGS_VIEW_RESULT_LIMIT
        elif ai_routing:
            plan_limit = _AI_ROUTING_LIMIT
        elif (
            model_settings or model_save or provider_snapshot or conversation_get
            or conversation_list or saved_receipt or model_resolve or turn_read
            or turn_settlement or conversation_append or conversation_title_update
            or application_presentation
        ):
            plan_limit = _OWNER_RESULT_LIMIT
        else:
            plan_limit = _JSON_LIMIT
        exchange = _Exchange(
            connection,
            plan_limit,
            permits_publication=(
                provider_remote_publication or provider_model_access_publication
                or conversation_title_update
                or model_save or turn_start or turn_settlement or conversation_confirmation
                or conversation_append or saved_input_bind or ledger_write
                or job_dispatch_status_settle or turn_cancellation or guidance_stop
                or ui_model_state_write or ui_preferences_write
                or calculator_settlement
            ),
            conversation_mutation=(
                conversation_confirmation or conversation_append or turn_cancellation
                or guidance_stop
            ),
            legacy_failure=(
                _TURN_CANCELLATION_LEGACY_FAILURE
                if turn_cancellation or guidance_stop else None
            ),
            requires_body_ready=(
                provider_remote_publication or provider_model_access_publication
                or conversation_title_update
                or model_access_effect_validation
                or public_prepare or saved_orchestration or ai_routing
                or application_presentation
                or ui_settings_view
                or conversation_complete or workflow_messages
                or shell_policy or mcp_gateway or media_inspect or file_list
                or file_search or file_read
                or model_access_projection or saved_input or scheduled_source_ledger
                or job_dispatch_status or saved_calculator
            ),
            ai_routing=ai_routing,
            public_provider_prepare=public_prepare,
            provider_remote_publication=provider_remote_publication,
            provider_model_access_publication=provider_model_access_publication,
            conversation_title_update=conversation_title_update,
            model_access_effect_validation=model_access_effect_validation,
            read_only_body=(
                model_access_effect_validation
                or public_prepare or application_presentation or ui_settings_view
                or conversation_complete or workflow_messages
                or shell_policy or mcp_gateway or media_inspect
                or file_list or file_search or file_read or model_access_projection
                or (saved_input and not saved_input_bind)
                or calculator_read_only
            ),
            model_access_projection=model_access_projection,
            conversation_complete=conversation_complete,
            mcp_gateway=mcp_gateway,
            media_inspect=media_inspect,
            ui_model_state_write=ui_model_state_write,
            ui_model_state_read=ui_model_state and not ui_model_state_write,
            ui_preferences_write=ui_preferences_write,
            file_list=file_list,
            file_search=file_search,
            ui_settings_view=ui_settings_view,
            saved_input=saved_input,
            scheduled_source_ledger=scheduled_source_ledger,
            job_dispatch_status=job_dispatch_status,
            saved_calculator=calculator_settlement,
        )
        try:
            if calculator_settlement:
                assert isinstance(borrow, NativeSavedCalculatorRequest)
                assert body_input is not None and prepared_start is not None
                post_permit_wait = _launcher_saved_calculator_post_permit_wait(
                    launcher, borrow, deadline_ns,
                )
                return exchange.run_saved_calculator(
                    borrow,
                    prepared_start,
                    body_input,
                    wait_seconds,
                    post_permit_wait,
                )
            return exchange.run(
                borrow,
                deadline_ns,
                wait_seconds,
                body_input=body_input,
                file_list_workspace=file_list_workspace,
                file_search_workspace=file_search_workspace,
                file_read_workspace=file_read_workspace,
                prepared_start=prepared_start,
            )
        except _FilePhysicalError as error:
            raise error.error from None
        except Exception as error:
            if error is exchange.confirmed_title_replacement_reported:
                exchange.confirmed_title_replacement_reported = None
                raise
            if error is exchange.confirmed_model_access_replacement_reported:
                exchange.confirmed_model_access_replacement_reported = None
                raise
            if error is exchange.confirmed_ui_model_state_rejection:
                exchange.confirmed_ui_model_state_rejection = None
                raise
            if exchange.started and not exchange.terminal:
                try:
                    exchange.cancel_and_confirm()
                except _ProtocolError as cleanup_error:
                    if not exchange.publication_possible and not saved_calculator:
                        raise cleanup_error from None
            if exchange.publication_possible:
                if conversation_title_update:
                    raise NativeConversationTitleUnconfirmed(
                        "native Conversation title publication was not confirmed",
                    ) from None
                if provider_remote_publication:
                    raise NativeProviderRemotePublicationUnconfirmed(
                        "native Provider publication was not confirmed",
                    ) from None
                if provider_model_access_publication:
                    raise NativeProviderModelAccessPublicationUnconfirmed(
                        "native Model Access publication was not confirmed",
                    ) from None
                if saved_calculator:
                    raise NativeSavedCalculatorPublicationUnconfirmed(
                        "permitted Calculator settlement could not be confirmed",
                    ) from None
                if ui_preferences_write:
                    raise NativeUiPreferencesPublicationUnconfirmed(
                        "permitted UI Preferences write could not be confirmed",
                    ) from None
                if ui_model_state_write:
                    raise NativeUiModelStatePublicationUnconfirmed(
                        "permitted UI Model State write could not be confirmed",
                    ) from None
                if conversation_append:
                    raise NativeConversationAppendPublicationUnconfirmed(
                        "native Conversation append publication could not be confirmed",
                    ) from None
                if conversation_confirmation:
                    raise NativeConversationConfirmationPublicationUnconfirmed(
                        "native Conversation confirmation publication could not be confirmed",
                    ) from None
                if turn_start:
                    raise HostPublicationUnconfirmed(
                        "native saved Turn start publication could not be confirmed",
                    ) from None
                if turn_cancellation:
                    raise NativeSavedTurnCancellationPublicationUnconfirmed(
                        "native saved Turn cancellation publication "
                        "could not be confirmed",
                    ) from None
                if guidance_stop:
                    raise NativeSavedTurnCancellationPublicationUnconfirmed(
                        "native saved Turn guidance stop publication "
                        "could not be confirmed",
                    ) from None
                if saved_input:
                    raise HostPublicationUnconfirmed(
                        "native Saved Turn input publication could not be confirmed",
                    ) from None
                if scheduled_source_ledger:
                    raise HostPublicationUnconfirmed(
                        "native Calendar source ledger publication could not be confirmed",
                    ) from None
                if job_dispatch_status:
                    raise HostPublicationUnconfirmed(
                        "native Broker status publication could not be confirmed",
                    ) from None
                if turn_settlement:
                    raise NativeSavedTurnSettlementPublicationUnconfirmed(
                        "native saved-turn settlement publication could not be confirmed",
                    ) from None
                raise NativeModelSavePublicationUnconfirmed(
                    "native Model Registry publication could not be confirmed",
                ) from None
            if isinstance(error, OSError) and not isinstance(
                error, (PermissionError, TimeoutError),
            ):
                raise _ProtocolError(_CONNECTION_ERROR) from None
            raise
