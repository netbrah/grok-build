---------------------------- MODULE StepExecution ----------------------------
EXTENDS Naturals, Sequences
CONSTANT Mutant

Steps == {1, 2}
MaxGen == 4
MaxCrashRestarts == 2
SignalKeys == {"k1"}
None == "None"

HasLiveChild(p, state, parent, det) ==
    \E c \in Steps : parent[c] = p /\ ~det[c] /\ state[c] # "Settled"

ExpectedLaneKey(log, seq, hash) ==
    LET prev == IF Len(log) = 0 THEN "root" ELSE log[Len(log)].laneKey
    IN <<prev, seq, hash>>

VARIABLES driverGen, stepState, intended, replayPolicy, attempts,
          crashRestarts, sideEffectExecs, lastEffectAttempt, signals, signalConsumes,
          budgetLeases, parentOf, detached, cancelRequested,
          parkReason, parkPayload, outcome, firstOutcome, wfLog,
          parkedInterrupted, leaseLeaked, spawnedUnderBadParent

stepCore == <<stepState, intended, replayPolicy, attempts, crashRestarts, sideEffectExecs, lastEffectAttempt>>
stepMeta == <<parentOf, detached, cancelRequested, parkReason, parkPayload>>
stepSignals == <<signals, signalConsumes>>
stepOutcomes == <<outcome, firstOutcome, budgetLeases>>
faultFlags == <<parkedInterrupted, leaseLeaked, spawnedUnderBadParent>>
vars == <<driverGen, stepCore, stepMeta, stepSignals, stepOutcomes, wfLog, faultFlags>>

Init ==
    /\ driverGen = 1
    /\ stepState = [s \in Steps |-> "Pending"]
    /\ intended = [s \in Steps |-> FALSE]
    /\ replayPolicy = [s \in Steps |-> "Never"]
    /\ attempts = [s \in Steps |-> 0]
    /\ crashRestarts = [s \in Steps |-> 0]
    /\ sideEffectExecs = [s \in Steps |-> 0]
    /\ lastEffectAttempt = [s \in Steps |-> 0]
    /\ signals = [p \in {1} \X SignalKeys |-> None]
    /\ signalConsumes = [p \in {1} \X SignalKeys |-> 0]
    /\ budgetLeases = [s \in Steps |-> None]
    /\ parentOf = [s \in Steps |-> 0]
    /\ detached = [s \in Steps |-> FALSE]
    /\ cancelRequested = [s \in Steps |-> FALSE]
    /\ parkReason = [s \in Steps |-> None]
    /\ parkPayload = [s \in Steps |-> None]
    /\ outcome = [s \in Steps |-> None]
    /\ firstOutcome = [s \in Steps |-> None]
    /\ wfLog = <<>>
    /\ parkedInterrupted = [s \in Steps |-> FALSE]
    /\ leaseLeaked = [s \in Steps |-> FALSE]
    /\ spawnedUnderBadParent = [s \in Steps |-> FALSE]

\* Commit durable StepIntended before execution. Double-keyed ReplayPolicy:
\* Safe only when both toolAllowsSafe and callerRequestsSafe hold.
CommitStepIntent(s, parent, isDetached, toolSafe, callerSafe, hasLease, isWorkflow, wfFault) ==
    /\ stepState[s] = "Pending"
    /\ (s = 1 => parent = 0 /\ ~isDetached /\ ~(hasLease /\ isWorkflow))
    /\ (s = 2 =>
            /\ stepState[1] # "Pending"
            /\ ~hasLease
            /\ ~toolSafe /\ ~callerSafe
            /\ \/ (parent = 1 /\ ~isWorkflow)
               \/ (parent = 0 /\ ~isDetached /\ isWorkflow /\ Len(wfLog) = 1))
    /\ ((~isWorkflow \/ Mutant # "M_SE11_WorkflowSeqGapOrDrift") => wfFault = "None")
    /\ (wfFault = "SeqGap" => Len(wfLog) = 0)
    /\ (wfFault = "LaneKeyDrift" => Len(wfLog) > 0)
    /\ LET badParent ==
               parent # 0 /\ (stepState[parent] \in {"Completing", "Settled"} \/ cancelRequested[parent])
           wfSeq == IF wfFault = "SeqGap" THEN 1 ELSE Len(wfLog)
           wfHash == "h1"
           wfKey == IF wfFault = "LaneKeyDrift"
                    THEN <<"drift", wfSeq, wfHash>>
                    ELSE ExpectedLaneKey(wfLog, wfSeq, wfHash)
       IN /\ (~badParent \/ Mutant = "M_SE8_SpawnChildUnderCancellingParent")
          /\ (isWorkflow => Len(wfLog) < 2)
          /\ stepState' = [stepState EXCEPT ![s] = "Intended"]
          /\ intended' = [intended EXCEPT ![s] = TRUE]
          /\ replayPolicy' = [replayPolicy EXCEPT ![s] =
                IF toolSafe /\ callerSafe THEN "Safe" ELSE "Never"]
          /\ budgetLeases' = [budgetLeases EXCEPT ![s] =
                IF hasLease THEN "Active" ELSE None]
          /\ parentOf' = [parentOf EXCEPT ![s] = parent]
          /\ detached' = [detached EXCEPT ![s] = isDetached]
          /\ spawnedUnderBadParent' = [spawnedUnderBadParent EXCEPT ![s] = badParent]
          /\ wfLog' = IF isWorkflow
                      THEN Append(wfLog, [seq |-> wfSeq, hash |-> wfHash, laneKey |-> wfKey])
                      ELSE wfLog
    /\ UNCHANGED <<driverGen, attempts, crashRestarts, sideEffectExecs, lastEffectAttempt,
                   cancelRequested, parkReason, parkPayload, stepSignals,
                   outcome, firstOutcome, parkedInterrupted, leaseLeaked>>

\* Commit durable StepAttemptStarted before running a step attempt.
StartStepAttempt(s) ==
    /\ stepState[s] = "Intended"
    /\ ~cancelRequested[s]
    /\ (replayPolicy[s] = "Never" => attempts[s] = 0 \/ Mutant = "M_SE2_RetryNeverOnRecover")
    /\ stepState' = [stepState EXCEPT ![s] = "Running"]
    /\ attempts' = [attempts EXCEPT ![s] = @ + 1]
    /\ UNCHANGED <<driverGen, intended, replayPolicy, crashRestarts, sideEffectExecs, lastEffectAttempt,
                   stepMeta, stepSignals, stepOutcomes, wfLog, faultFlags>>

\* Side effect execution requires durable StepIntended and StepAttemptStarted on the active attempt.
ExecuteSideEffect(s) ==
    /\ s = 1
    /\ \/ (stepState[s] = "Running" /\ intended[s] /\ attempts[s] >= 1 /\ lastEffectAttempt[s] < attempts[s])
       \/ (Mutant = "M_SE1_ExecBeforeIntent" /\ stepState[s] = "Pending" /\ sideEffectExecs[s] = 0)
    /\ sideEffectExecs' = [sideEffectExecs EXCEPT ![s] = @ + 1]
    /\ lastEffectAttempt' = [lastEffectAttempt EXCEPT ![s] = attempts[s]]
    /\ UNCHANGED <<driverGen, stepState, intended, replayPolicy, attempts, crashRestarts,
                   stepMeta, stepSignals, stepOutcomes, wfLog, faultFlags>>

\* Clean progress checkpoint resets consecutive crash restarts.
CheckpointStepProgress(s) ==
    /\ stepState[s] = "Running"
    /\ crashRestarts[s] > 0
    /\ crashRestarts' = [crashRestarts EXCEPT ![s] = 0]
    /\ UNCHANGED <<driverGen, stepState, intended, replayPolicy, attempts, sideEffectExecs, lastEffectAttempt,
                   stepMeta, stepSignals, stepOutcomes, wfLog, faultFlags>>

\* Park a running step. HumanInteraction requires a mandatory CAS prompt_payload_blob.
ParkStep(s, reason, hasPayloadBlob) ==
    /\ stepState[s] = "Running"
    /\ reason \in IF s = 1 THEN {"HumanInteraction", "Signal", "ChildSteps"} ELSE {"HumanInteraction"}
    /\ (reason = "ChildSteps" => HasLiveChild(s, stepState, parentOf, detached))
    /\ (reason = "HumanInteraction" => hasPayloadBlob \/ Mutant = "M_SE10_ParkHumanWithoutPayload")
    /\ (reason # "HumanInteraction" => ~hasPayloadBlob)
    /\ stepState' = [stepState EXCEPT ![s] = "Parked"]
    /\ crashRestarts' = [crashRestarts EXCEPT ![s] = 0]
    /\ parkReason' = [parkReason EXCEPT ![s] = reason]
    /\ parkPayload' = [parkPayload EXCEPT ![s] = IF hasPayloadBlob THEN "BlobHash" ELSE None]
    /\ UNCHANGED <<driverGen, intended, replayPolicy, attempts, sideEffectExecs, lastEffectAttempt,
                   parentOf, detached, cancelRequested, stepSignals, stepOutcomes,
                   wfLog, faultFlags>>

\* Out-of-band signal delivery. Single-use per (step, key) regardless of delivery_id.
DeliverSignal(k) ==
    /\ stepState[1] \in {"Intended", "Running", "Parked"}
    /\ \/ signals[<<1, k>>] = None
       \/ (signals[<<1, k>>] = "Consumed" /\ Mutant = "M_SE5_DoubleConsumeSignal")
    /\ signals' = [signals EXCEPT ![<<1, k>>] = "Buffered"]
    /\ UNCHANGED <<driverGen, stepCore, stepMeta, signalConsumes, stepOutcomes, wfLog, faultFlags>>

\* Wake a parked step. Signal wakes consume the buffered signal once.
WakeParkedStep(s) ==
    /\ stepState[s] = "Parked"
    /\ (parkReason[s] = "Signal" => s = 1 /\ signals[<<1, "k1">>] = "Buffered")
    /\ (parkReason[s] = "ChildSteps" => ~HasLiveChild(s, stepState, parentOf, detached))
    /\ stepState' = [stepState EXCEPT ![s] = "Running"]
    /\ parkReason' = [parkReason EXCEPT ![s] = None]
    /\ parkPayload' = [parkPayload EXCEPT ![s] = None]
    /\ signals' = IF parkReason[s] = "Signal"
                  THEN [signals EXCEPT ![<<1, "k1">>] = "Consumed"]
                  ELSE signals
    /\ signalConsumes' = IF parkReason[s] = "Signal"
                         THEN [signalConsumes EXCEPT ![<<1, "k1">>] = @ + 1]
                         ELSE signalConsumes
    /\ UNCHANGED <<driverGen, intended, replayPolicy, attempts, crashRestarts, sideEffectExecs, lastEffectAttempt,
                   parentOf, detached, cancelRequested, stepOutcomes, wfLog, faultFlags>>

\* Non-destructive wait interrupt resumes the parked waiter without cancelling waited children.
InterruptWaitNonDestructive(s) ==
    /\ stepState[s] = "Parked"
    /\ parkReason[s] = "ChildSteps"
    /\ stepState' = [stepState EXCEPT ![s] = "Running"]
    /\ parkReason' = [parkReason EXCEPT ![s] = None]
    /\ parkPayload' = [parkPayload EXCEPT ![s] = None]
    /\ UNCHANGED <<driverGen, intended, replayPolicy, attempts, crashRestarts, sideEffectExecs, lastEffectAttempt,
                   parentOf, detached, cancelRequested, stepSignals, stepOutcomes, wfLog, faultFlags>>

\* Out-of-band cancel request. Drains parent if live non-detached children exist.
RequestCancelStep(s) ==
    /\ s = 1
    /\ stepState[s] \in {"Intended", "Running", "Parked"}
    /\ ~cancelRequested[s]
    /\ cancelRequested' = [cancelRequested EXCEPT ![s] = TRUE]
    /\ stepState' = IF HasLiveChild(s, stepState, parentOf, detached)
                    THEN [stepState EXCEPT ![s] = "Completing"]
                    ELSE stepState
    /\ parkReason' = IF HasLiveChild(s, stepState, parentOf, detached)
                     THEN [parkReason EXCEPT ![s] = None]
                     ELSE parkReason
    /\ parkPayload' = IF HasLiveChild(s, stepState, parentOf, detached)
                      THEN [parkPayload EXCEPT ![s] = None]
                      ELSE parkPayload
    /\ UNCHANGED <<driverGen, intended, replayPolicy, attempts, crashRestarts, sideEffectExecs, lastEffectAttempt,
                   parentOf, detached, stepSignals, stepOutcomes, wfLog, faultFlags>>

\* Commit step result or enter Completing drain while non-detached children remain live.
CommitStepResultOrDrain(s) ==
    LET out == IF cancelRequested[s] THEN "Cancelled" ELSE "Succeeded"
        liveChild == HasLiveChild(s, stepState, parentOf, detached)
    IN /\ \/ ((stepState[s] \in {"Running", "Parked"} \/ (stepState[s] = "Intended" /\ cancelRequested[s])) /\
              IF liveChild /\ Mutant # "M_SE9_SettleParentWithLiveChild"
              THEN /\ stepState' = [stepState EXCEPT ![s] = "Completing"]
                   /\ outcome' = outcome
                   /\ firstOutcome' = firstOutcome
                   /\ budgetLeases' = budgetLeases
              ELSE /\ stepState' = [stepState EXCEPT ![s] = "Settled"]
                   /\ outcome' = [outcome EXCEPT ![s] = out]
                   /\ firstOutcome' = [firstOutcome EXCEPT ![s] = IF @ = None THEN out ELSE @]
                   /\ budgetLeases' = [budgetLeases EXCEPT ![s] =
                         IF @ = "Active" THEN "Released" ELSE @])
          \/ (Mutant = "M_SE6_LateResultWinsAfterRecovery" /\
              driverGen > 1 /\ stepState[s] = "Settled" /\ outcome[s] = "Interrupted" /\
              /\ stepState' = stepState
              /\ outcome' = [outcome EXCEPT ![s] = "Succeeded"]
              /\ firstOutcome' = firstOutcome
              /\ budgetLeases' = budgetLeases)
       /\ parkReason' = [parkReason EXCEPT ![s] = None]
       /\ parkPayload' = [parkPayload EXCEPT ![s] = None]
       /\ UNCHANGED <<driverGen, intended, replayPolicy, attempts, crashRestarts, sideEffectExecs, lastEffectAttempt,
                      parentOf, detached, cancelRequested, stepSignals, wfLog, faultFlags>>

\* Finalize a draining parent once all non-detached children have settled.
FinalizeDrainedStep(s) ==
    /\ stepState[s] = "Completing"
    /\ ~HasLiveChild(s, stepState, parentOf, detached)
    /\ LET out == IF outcome[s] # None THEN outcome[s]
                  ELSE IF cancelRequested[s] THEN "Cancelled" ELSE "Succeeded"
       IN /\ stepState' = [stepState EXCEPT ![s] = "Settled"]
          /\ outcome' = [outcome EXCEPT ![s] = out]
          /\ firstOutcome' = [firstOutcome EXCEPT ![s] = IF @ = None THEN out ELSE @]
          /\ budgetLeases' = [budgetLeases EXCEPT ![s] =
                IF @ = "Active" THEN "Released" ELSE @]
    /\ UNCHANGED <<driverGen, intended, replayPolicy, attempts, crashRestarts, sideEffectExecs, lastEffectAttempt,
                   stepMeta, stepSignals, wfLog, faultFlags>>

\* Crash and successor generation recovery.
\* Parked steps survive uninterrupted; active leases on Running steps are charged;
\* Cancelled Running steps settle Cancelled (never Intended);
\* Never steps settle Interrupted; Safe steps retry up to MaxCrashRestarts.
CrashAndRecover ==
    /\ driverGen < MaxGen
    /\ \E s \in Steps : stepState[s] \in {"Running", "Parked"}
    /\ driverGen' = driverGen + 1
    /\ LET nextStateFor(s) ==
               IF stepState[s] = "Parked" THEN
                   IF Mutant = "M_SE4_CrashInterruptsParkedStep" THEN "Settled" ELSE "Parked"
               ELSE IF stepState[s] = "Running" THEN
                   IF cancelRequested[s] THEN
                       "Settled"
                   ELSE IF replayPolicy[s] = "Never" THEN
                       IF Mutant = "M_SE2_RetryNeverOnRecover" THEN "Intended"
                       ELSE "Settled"
                   ELSE \* Safe
                       IF crashRestarts[s] >= MaxCrashRestarts /\ Mutant # "M_SE3_UnboundedSafeCrashLoop"
                       THEN "Settled"
                       ELSE "Intended"
               ELSE stepState[s]
           \* Respect bottom-up child settlement if a Running parent dies while a non-detached child survives.
           finalState(s) ==
               IF stepState[s] = "Running" /\ nextStateFor(s) = "Settled" /\
                  (\E c \in Steps : parentOf[c] = s /\ ~detached[c] /\ nextStateFor(c) # "Settled")
               THEN "Completing"
               ELSE nextStateFor(s)
           nextOutcome(s) ==
               IF stepState[s] = "Parked" /\ Mutant = "M_SE4_CrashInterruptsParkedStep" THEN "Interrupted"
               ELSE IF stepState[s] = "Running" /\ cancelRequested[s] THEN "Cancelled"
               ELSE IF stepState[s] = "Running" /\ nextStateFor(s) = "Settled" THEN
                   IF replayPolicy[s] = "Never" THEN "Interrupted" ELSE "RestartLimitExceeded"
               ELSE outcome[s]
           nextRestarts(s) ==
               IF stepState[s] = "Running" /\ ~cancelRequested[s] /\ replayPolicy[s] = "Safe" /\ nextStateFor(s) = "Intended"
               THEN crashRestarts[s] + 1
               ELSE crashRestarts[s]
           nextLease(s) ==
               IF stepState[s] = "Running" /\ budgetLeases[s] = "Active" THEN
                   IF Mutant = "M_SE7_LeaseLeakedOnCrash" THEN None ELSE "Charged"
               ELSE budgetLeases[s]
       IN /\ stepState' = [s \in Steps |-> finalState(s)]
          /\ outcome' = [s \in Steps |-> nextOutcome(s)]
          /\ firstOutcome' = [s \in Steps |->
                IF firstOutcome[s] = None /\ finalState(s) = "Settled"
                THEN nextOutcome(s) ELSE firstOutcome[s]]
          /\ crashRestarts' = [s \in Steps |-> nextRestarts(s)]
          /\ budgetLeases' = [s \in Steps |-> nextLease(s)]
          /\ parkedInterrupted' = [s \in Steps |->
                parkedInterrupted[s] \/
                (stepState[s] = "Parked" /\
                 (finalState(s) # "Parked" \/ nextOutcome(s) # outcome[s] \/ nextRestarts(s) # crashRestarts[s]))]
          /\ leaseLeaked' = [s \in Steps |->
                leaseLeaked[s] \/
                (stepState[s] = "Running" /\ budgetLeases[s] = "Active" /\ nextLease(s) # "Charged")]
          /\ parkReason' = [s \in Steps |->
                IF stepState[s] = "Parked" /\ Mutant = "M_SE4_CrashInterruptsParkedStep" THEN None ELSE parkReason[s]]
          /\ parkPayload' = [s \in Steps |->
                IF stepState[s] = "Parked" /\ Mutant = "M_SE4_CrashInterruptsParkedStep" THEN None ELSE parkPayload[s]]
    /\ UNCHANGED <<intended, replayPolicy, attempts, sideEffectExecs, lastEffectAttempt,
                   parentOf, detached, cancelRequested, stepSignals, wfLog,
                   spawnedUnderBadParent>>

\* Replay a memoized settled step without re-executing side effects or starting attempts.
ReplayMemoizedStep(s) ==
    /\ stepState[s] = "Settled"
    /\ UNCHANGED vars

Next ==
    \/ \E s \in Steps, parent \in {0, 1}, isDetached \in BOOLEAN,
          toolSafe \in BOOLEAN, callerSafe \in BOOLEAN,
          hasLease \in BOOLEAN, isWorkflow \in BOOLEAN,
          wfFault \in {"None", "SeqGap", "LaneKeyDrift"} :
          CommitStepIntent(s, parent, isDetached, toolSafe, callerSafe, hasLease, isWorkflow, wfFault)
    \/ \E s \in Steps : StartStepAttempt(s)
    \/ \E s \in Steps : ExecuteSideEffect(s)
    \/ \E s \in Steps : CheckpointStepProgress(s)
    \/ \E s \in Steps, reason \in {"HumanInteraction", "Signal", "ChildSteps"},
          hasPayloadBlob \in BOOLEAN :
          ParkStep(s, reason, hasPayloadBlob)
    \/ \E k \in SignalKeys : DeliverSignal(k)
    \/ \E s \in Steps : WakeParkedStep(s)
    \/ \E s \in Steps : InterruptWaitNonDestructive(s)
    \/ \E s \in Steps : RequestCancelStep(s)
    \/ \E s \in Steps : CommitStepResultOrDrain(s)
    \/ \E s \in Steps : FinalizeDrainedStep(s)
    \/ \E s \in Steps : ReplayMemoizedStep(s)
    \/ CrashAndRecover

\* 11 Safety Invariants

IntentAndAttemptBeforeEffect ==
    \A s \in Steps :
        sideEffectExecs[s] > 0 =>
            (intended[s] /\ attempts[s] >= 1 /\ sideEffectExecs[s] <= attempts[s] /\ lastEffectAttempt[s] <= attempts[s])

NeverStepAtMostOnce ==
    \A s \in Steps :
        replayPolicy[s] = "Never" =>
            (attempts[s] <= 1 /\ sideEffectExecs[s] <= 1)

SafeStepBoundedCrashRetries ==
    \A s \in Steps :
        crashRestarts[s] <= MaxCrashRestarts

ParkedStepSurvivesCrashUninterrupted ==
    \A s \in Steps : ~parkedInterrupted[s]

SignalSingleUsePerStepKey ==
    \A k \in SignalKeys : signalConsumes[<<1, k>>] <= 1

MemoizedResultStable ==
    \A s \in Steps :
        firstOutcome[s] # None => outcome[s] = firstOutcome[s]

UnresolvedLeaseChargedOnRecover ==
    \A s \in Steps :
        ~leaseLeaked[s] /\ (stepState[s] = "Settled" => budgetLeases[s] # "Active")

NoChildSpawnUnderDrainingOrSettledParent ==
    \A s \in Steps : ~spawnedUnderBadParent[s]

ChildCancellationBottomUp ==
    \A p \in Steps :
        stepState[p] = "Settled" =>
            \A c \in Steps : (parentOf[c] = p /\ ~detached[c]) => stepState[c] = "Settled"

ParkedHumanInteractionHasPayload ==
    \A s \in Steps :
        (stepState[s] = "Parked" /\ parkReason[s] = "HumanInteraction") =>
            parkPayload[s] = "BlobHash"

WorkflowSeqDeterministicReplay ==
    \A i \in 1..Len(wfLog) :
        /\ wfLog[i].seq = i - 1
        /\ wfLog[i].laneKey =
               <<IF i = 1 THEN "root" ELSE wfLog[i - 1].laneKey, wfLog[i].seq, wfLog[i].hash>>

=============================================================================
