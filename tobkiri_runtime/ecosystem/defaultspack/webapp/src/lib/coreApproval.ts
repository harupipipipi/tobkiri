import type { InteractiveApprovalRequest } from "./api";
import { loadTauriInvoke, type TauriInvoke } from "./desktopTransport";

export type ApprovalWindowRoute =
  | { kind: "legacy"; requestId: string }
  | { kind: "core"; promptId: string }
  | { kind: "invalid" };

export type CoreApprovalAnswer = {
  promptId: string;
  snapshotDigest: string;
  decision: "approve" | "deny";
  confirmationText: string;
};

const HEX_PROMPT_ID = /^[0-9a-f]{32}$/;

/** Parse the dedicated approval route without allowing Core and legacy selectors to mix. */
export function parseApprovalWindowRoute(search: string): ApprovalWindowRoute {
  const params = new URLSearchParams(search.startsWith("?") ? search.slice(1) : search);
  const promptIds = params.getAll("core_prompt_id");

  if (promptIds.length > 0) {
    if (promptIds.length !== 1 || [...params.keys()].length !== 1) return { kind: "invalid" };
    const promptId = promptIds[0];
    if (!HEX_PROMPT_ID.test(promptId)) return { kind: "invalid" };
    return { kind: "core", promptId };
  }

  return {
    kind: "legacy",
    requestId: params.get("request_id")?.trim() ?? "",
  };
}

/** Bind the Core approval transport to the two narrowly scoped native commands. */
export function createCoreApprovalCommands(invoke: TauriInvoke) {
  return {
    read(promptId: string): Promise<InteractiveApprovalRequest> {
      return invoke<InteractiveApprovalRequest>("core_approval_read", { promptId });
    },
    answer(input: CoreApprovalAnswer): Promise<InteractiveApprovalRequest> {
      return invoke<InteractiveApprovalRequest>("core_approval_answer", {
        promptId: input.promptId,
        snapshotDigest: input.snapshotDigest,
        decision: input.decision,
        confirmationText: input.confirmationText,
      });
    },
  };
}

async function coreApprovalCommands() {
  const invoke = await loadTauriInvoke();
  if (!invoke) throw new Error("AUTHORITY_UI_OPERATOR_UNAVAILABLE");
  return createCoreApprovalCommands(invoke);
}

export async function readCoreApproval(
  promptId: string,
): Promise<InteractiveApprovalRequest> {
  return (await coreApprovalCommands()).read(promptId);
}

export async function answerCoreApproval(
  input: CoreApprovalAnswer,
): Promise<InteractiveApprovalRequest> {
  return (await coreApprovalCommands()).answer(input);
}
