def pid: type == "number" and . == floor and . > 1 and . < 2147483648;
def ms: type == "number" and . == floor and . >= 0 and . < 2147483648;
def ns: type == "number" and . == floor and . >= 0 and . <= 180000000000;

select(length == 1) | .[0] |
select(
  .scenario == "quit-channel" and .delayedQuitControl == false and
  .driverSHA256 == $driver and .relaySHA256 == "06657c934d1aa8be27ffabcbf9c555e3c900fb2ef8418cc901f13a7bbdec7a89" and
  .executableSHA256 == $executable and .newExecutableSHA256 == $executable and
  (.oldPID | pid) and (.newPID | pid) and .newPID != .oldPID and
  .exactDraftOnDiskAfterExit == true and .exactDraftRestored == true and .baselineStillOnDiskBeforeExitAction == true and
  .thirdChannelControlDetected == true and .relayRejectedPostControlAttempts == 1 and
  (.peerCheckedChannels | type == "number" and . == floor and . >= 3) and
  .clientMessagePostAttempts == 0 and .peerNewPosts == 0 and
  (.upstreamPostCheckPassed | type == "boolean") and
  .ordinaryRecoveryConfirmed == .upstreamPostCheckPassed and
  (if .upstreamPostCheckPassed then .upstreamClientMessagePostAttempts == 0
   else (has("upstreamClientMessagePostAttempts") | not) end) and
  (.finalEditToExitActionMs | ms) and (.finalEditToObservedProcessExitMs | ms) and
  .finalEditToObservedProcessExitMs >= .finalEditToExitActionMs and
  .processExitNoteStatus == 2 and (.finalEditToProcessExitNoteMs | ms) and
  (.finalEditToBeforeExitActionMs | ms) and
  .finalEditToBeforeExitActionMs <= .finalEditToProcessExitNoteMs and
  (($status == 0 and .quickExitConfirmed == true and .upstreamPostCheckPassed == true and
     .finalEditToExitActionMs < 80 and .finalEditToObservedProcessExitMs < 140) or
   ($status == 4 and .quickExitConfirmed == false and
     (.finalEditToExitActionMs >= 80 or .finalEditToObservedProcessExitMs >= 140))) and
  (.quitTimeline |
    type == "object" and
    (keys == ["entryMinusPostReturnNs", "entryToOwnerStoppedNs", "finishToNoteObservedNs",
              "ownerStoppedToFinishNs", "route"]) and
    (.route == "app_menu" or .route == "native_window_destroyed") and
    (.entryMinusPostReturnNs | type == "number" and . == floor and (if . < 0 then -. else . end | ns)) and
    (.entryToOwnerStoppedNs | ns) and (.ownerStoppedToFinishNs | ns) and (.finishToNoteObservedNs | ns))
) |
{
  diagnosticBuild: {
    sourceSHA: $source, sourceTreeSHA: $sourceTree,
    diagnosticSHA: $diagnostic, diagnosticTreeSHA: $diagnosticTree, patchSHA256: $patch,
    archiveSHA256: $archive, executableSHA256: $executable,
    executablePath: "Postroom.app/Contents/MacOS/postroom"
  },
  harnessSHA: $harness, harnessBaseSHA: $harnessBase, exitStatus: $status, scenario,
  evidence: {
    oldPID, newPID, driverSHA256, relaySHA256, exactDraftOnDiskAfterExit, exactDraftRestored,
    baselineStillOnDiskBeforeExitAction, quickExitConfirmed, ordinaryRecoveryConfirmed,
    upstreamPostCheckPassed, clientMessagePostAttempts, peerNewPosts, upstreamClientMessagePostAttempts,
    finalEditToExitActionMs, finalEditToObservedProcessExitMs, finalEditToProcessExitNoteMs,
    quitTimeline
  }
}
