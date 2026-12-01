import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { resolve } from "node:path";
import test from "node:test";

import type { TauriInvoke } from "./desktopTransport";
import {
  createCoreApprovalCommands,
  parseApprovalWindowRoute,
} from "./coreApproval";

const promptId = "ab".repeat(16);
const componentSource = readFileSync(
  resolve(import.meta.dirname, "..", "components", "AuthorityApprovalWindow.tsx"),
  "utf8",
);

test("Core approval route accepts one opaque hexadecimal prompt id", () => {
  assert.deepEqual(
    parseApprovalWindowRoute(`?core_prompt_id=${promptId}`),
    { kind: "core", promptId },
  );
});

test("Core approval route rejects malformed, duplicate, or mixed selectors without legacy fallback", () => {
  for (const search of [
    "?core_prompt_id=",
    "?core_prompt_id=not-hex",
    `?core_prompt_id=${"A".repeat(32)}`,
    `?core_prompt_id=${"a".repeat(31)}`,
    `?core_prompt_id=${promptId}&core_prompt_id=${promptId}`,
    `?core_prompt_id=${promptId}&request_id=legacy-approval`,
    `?core_prompt_id=${promptId}&request_id=`,
  ]) {
    assert.deepEqual(parseApprovalWindowRoute(search), { kind: "invalid" }, search);
  }
});

test("legacy approval route keeps its request id behavior when Core selector is absent", () => {
  assert.deepEqual(
    parseApprovalWindowRoute("?request_id=%20legacy-approval%20"),
    { kind: "legacy", requestId: "legacy-approval" },
  );
  assert.deepEqual(parseApprovalWindowRoute(""), { kind: "legacy", requestId: "" });
});

test("Core approval commands send only the exact native command arguments", async () => {
  const calls: Array<[string, Record<string, unknown> | undefined]> = [];
  const invoke: TauriInvoke = async <T>(
    command: string,
    args?: Record<string, unknown>,
  ): Promise<T> => {
    calls.push([command, args]);
    return {} as T;
  };
  const commands = createCoreApprovalCommands(invoke);

  await commands.read(promptId);
  await commands.answer({
    promptId,
    snapshotDigest: "b".repeat(64),
    decision: "approve",
    confirmationText: "confirm phrase",
  });
  await commands.answer({
    promptId,
    snapshotDigest: "c".repeat(64),
    decision: "deny",
    confirmationText: "",
  });

  assert.deepEqual(calls, [
    ["core_approval_read", { promptId }],
    ["core_approval_answer", {
      promptId,
      snapshotDigest: "b".repeat(64),
      decision: "approve",
      confirmationText: "confirm phrase",
    }],
    ["core_approval_answer", {
      promptId,
      snapshotDigest: "c".repeat(64),
      decision: "deny",
      confirmationText: "",
    }],
  ]);
});

test("Core decisions require a trusted click and use the displayed snapshot without legacy authority calls", () => {
  const approveStart = componentSource.indexOf("const approve = async");
  const denyStart = componentSource.indexOf("const deny = async", approveStart);
  assert.notEqual(approveStart, -1);
  assert.notEqual(denyStart, -1);
  const approve = componentSource.slice(approveStart, denyStart);
  const deny = componentSource.slice(denyStart);

  assert.match(approve, /approvalRoute\.kind === "core" && event\.nativeEvent\.isTrusted !== true/);
  assert.match(deny, /approvalRoute\.kind === "core" && event\.nativeEvent\.isTrusted !== true/);

  for (const handler of [approve, deny]) {
    const tryStart = handler.indexOf("try {");
    const coreStart = handler.indexOf('if (approvalRoute.kind === "core") {', tryStart);
    const legacyStart = handler.indexOf("} else {", coreStart);
    assert.notEqual(coreStart, -1);
    assert.notEqual(legacyStart, -1);
    const coreBranch = handler.slice(coreStart, legacyStart);
    assert.match(coreBranch, /snapshotDigest: request\.request_snapshot_digest/);
    assert.doesNotMatch(
      coreBranch,
      /readAuthoritativeRequest|interactiveApprovalResources|getAuthorityApprovalContext/,
    );
  }
});
