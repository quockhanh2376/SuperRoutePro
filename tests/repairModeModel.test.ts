import test from "node:test";
import assert from "node:assert/strict";

import {
  formatRepairCountdown,
  getProfileSensitiveActionHint,
  getRepairModeBadgeLabel,
  isMachineRepairEnabled,
  isProfileSensitiveActionEnabled,
} from "../src/repairModeModel.ts";

test("repair mode badge defaults to locked", () => {
  assert.equal(getRepairModeBadgeLabel(true), "Repair Mode: Locked");
  assert.equal(getRepairModeBadgeLabel(false), "Repair Mode: Unlocked");
});

test("repair countdown is formatted as zero-padded minutes and seconds", () => {
  assert.equal(formatRepairCountdown(3600), "60:00");
  assert.equal(formatRepairCountdown(3599), "59:59");
  assert.equal(formatRepairCountdown(65), "01:05");
  assert.equal(formatRepairCountdown(0), "00:00");
  assert.equal(formatRepairCountdown(-3), "00:00");
});

test("machine repair actions stay disabled while repair mode is locked", () => {
  assert.equal(isMachineRepairEnabled({ locked: true }), false);
  assert.equal(isMachineRepairEnabled({ locked: false }), true);
});

test("profile-sensitive actions become enabled immediately after unlock", () => {
  assert.equal(
    isProfileSensitiveActionEnabled({ locked: false, selectedTargetSid: null }),
    true,
  );
  assert.equal(
    getProfileSensitiveActionHint({ locked: false, selectedTargetSid: null }),
    "",
  );
  assert.equal(
    isProfileSensitiveActionEnabled({ locked: false, selectedTargetSid: "S-1-5-21-1001" }),
    true,
  );
  assert.equal(
    getProfileSensitiveActionHint({ locked: true, selectedTargetSid: "S-1-5-21-1001" }),
    "Unlock Repair Mode before running profile cleanup or app removal.",
  );
});
