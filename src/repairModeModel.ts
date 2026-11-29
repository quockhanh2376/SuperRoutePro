export type RepairModeUiState = {
  locked: boolean;
  selectedTargetSid: string | null;
};

export function getRepairModeBadgeLabel(locked: boolean): string {
  return locked ? "Repair Mode: Locked" : "Repair Mode: Unlocked";
}

/** Formats the remaining unlock time as `MM:SS` (for example 3599 -> "59:59"). */
export function formatRepairCountdown(secondsLeft: number): string {
  const total = Math.max(0, Math.floor(secondsLeft));
  const minutes = String(Math.floor(total / 60)).padStart(2, "0");
  const seconds = String(total % 60).padStart(2, "0");
  return `${minutes}:${seconds}`;
}

export function isMachineRepairEnabled(state: Pick<RepairModeUiState, "locked">): boolean {
  return !state.locked;
}

export function isProfileSensitiveActionEnabled(state: RepairModeUiState): boolean {
  return !state.locked;
}

export function getProfileSensitiveActionHint(state: RepairModeUiState): string {
  if (state.locked) {
    return "Unlock Repair Mode before running profile cleanup or app removal.";
  }

  return "";
}
