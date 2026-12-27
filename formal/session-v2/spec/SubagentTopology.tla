-------------------------- MODULE SubagentTopology --------------------------
EXTENDS Naturals, Sequences, FiniteSets
CONSTANT Mutant

Workers == {"a1", "a2"}
Agents == {"root", "a1", "a2"}
Teams == {"t1", "t2"}
Planes == {"StatelessTask", "Team"}
Topologies == {"HubAndSpoke", "PeerMesh"}
CapModes == {"ReadOnly", "Plan", "Write"}
MaxDepth == 2
MaxResident == 1
MaxMessages == 2
None == "None"

CapRank(c) ==
    CASE c = "ReadOnly" -> 1
      [] c = "Plan"     -> 2
      [] c = "Write"    -> 3
      [] OTHER          -> 0

CanonicalPath(a) ==
    IF a = "root" THEN "/root" ELSE "/root/" \o a

VARIABLES teamTopology, rootState,
          plane, teamScope, parent, depth, initialDepth,
          state, resident, activeTurns,
          capMode, persistedContractCap, hasTeamTools,
          mailbox, sentMsgIds, msgCounter,
          reservedNames, attachedHandles, reattached,
          waiterActive, waiterWoken,
          groupWakeEmitted, groupWokenMembers,
          settledResults, journaledLanes,
          spawnedWhileParentDraining

workerCore == <<plane, teamScope, parent, depth, initialDepth, state, resident, activeTurns>>
workerCaps == <<capMode, persistedContractCap, hasTeamTools>>
mailVars == <<mailbox, sentMsgIds, msgCounter>>
lifecycleVars == <<reservedNames, attachedHandles, reattached, waiterActive, waiterWoken,
                   groupWakeEmitted, groupWokenMembers, settledResults, journaledLanes,
                   spawnedWhileParentDraining>>
vars == <<teamTopology, rootState, workerCore, workerCaps, mailVars, lifecycleVars>>

ResidentTeamWorkers ==
    {w \in Workers : plane[w] = "Team" /\ resident[w]}

HasLiveChild(a) ==
    \E c \in Workers : parent[c] = a /\ state[c] \notin {"Absent", "TornDown"}

Init ==
    /\ teamTopology = "HubAndSpoke"
    /\ rootState = "Running"
    /\ plane = [w \in Workers |-> None]
    /\ teamScope = [w \in Workers |-> None]
    /\ parent = [w \in Workers |-> None]
    /\ depth = [w \in Workers |-> 0]
    /\ initialDepth = [w \in Workers |-> 0]
    /\ state = [w \in Workers |-> "Absent"]
    /\ resident = [w \in Workers |-> FALSE]
    /\ activeTurns = [w \in Workers |-> 0]
    /\ capMode = [w \in Workers |-> None]
    /\ persistedContractCap = [w \in Workers |-> None]
    /\ hasTeamTools = [w \in Workers |-> FALSE]
    /\ mailbox = {}
    /\ sentMsgIds = {}
    /\ msgCounter = 0
    /\ reservedNames = {}
    /\ attachedHandles = {}
    /\ reattached = {}
    /\ waiterActive = FALSE
    /\ waiterWoken = FALSE
    /\ groupWakeEmitted = FALSE
    /\ groupWokenMembers = {}
    /\ settledResults = {}
    /\ journaledLanes = {}
    /\ spawnedWhileParentDraining = [w \in Workers |-> FALSE]

\* Spawn a StatelessTask (Plane 1) or opt-in Team worker (Plane 2) under parent par.
\* Under M_ST3_ChildWidensCapabilityOrDepth, depthBump \in {0, 1} allows exercising
\* the exceedsDepth fault branch (newDepth = 3 > MaxDepth) independently of exceedsCap;
\* in all other configs depthBump is fixed to 0 with zero base state-space impact.
SpawnWorker(w, par, p, tm, topo, cap, depthBump) ==
    /\ state[w] = "Absent"
    /\ (depthBump = 0 \/ (Mutant = "M_ST3_ChildWidensCapabilityOrDepth" /\ par = "a1"))
    /\ (w = "a1" =>
            /\ par = "root"
            /\ (p = "Team" => tm = "t1" /\ topo \in Topologies)
            /\ (p = "StatelessTask" => tm = None /\ topo = "HubAndSpoke"))
    /\ (w = "a2" =>
            /\ state["a1"] # "Absent"
            /\ topo = teamTopology
            /\ par \in {"root", "a1"}
            /\ (plane["a1"] = "StatelessTask" => p = "StatelessTask" /\ tm = None)
            /\ (plane["a1"] = "Team" =>
                    /\ p = "Team"
                    /\ (par = "root" => tm \in Teams)
                    /\ (par = "a1" => tm = teamScope["a1"])))
    /\ (par = "a1" => state["a1"] \in {"Running", "Draining", "TornDown"})
    /\ LET parentDraining ==
               (par = "root" /\ rootState \in {"Draining", "TornDown"})
               \/ (par \in Workers /\ state[par] \in {"Draining", "TornDown"})
           parCap == IF par = "root" THEN "Write" ELSE capMode[par]
           newDepth == IF par = "root" THEN 1 ELSE depth[par] + 1 + depthBump
           exceedsCap == CapRank(cap) > CapRank(parCap)
           exceedsDepth == newDepth > MaxDepth
           atResidencyCap == p = "Team" /\ Cardinality(ResidentTeamWorkers) >= MaxResident
           leakTools ==
               Mutant = "M_ST1_LeakTeamToolToStatelessOrReadOnly"
               /\ (p = "StatelessTask" \/ cap # "Write")
           grantTools == (p = "Team" /\ cap = "Write") \/ leakTools
       IN /\ (~parentDraining \/ Mutant = "M_ST13_AllowSpawnDuringParentDrain")
          /\ ((~exceedsCap /\ ~exceedsDepth) \/ Mutant = "M_ST3_ChildWidensCapabilityOrDepth")
          /\ (~atResidencyCap \/ Mutant = "M_ST14_ExceedResidencyCapOrBypassHub")
          /\ teamTopology' = topo
          /\ plane' = [plane EXCEPT ![w] = p]
          /\ teamScope' = [teamScope EXCEPT ![w] = tm]
          /\ parent' = [parent EXCEPT ![w] = par]
          /\ depth' = [depth EXCEPT ![w] = newDepth]
          /\ initialDepth' = [initialDepth EXCEPT ![w] = newDepth]
          /\ state' = [state EXCEPT ![w] = "Running"]
          /\ resident' = [resident EXCEPT ![w] = TRUE]
          /\ activeTurns' = [activeTurns EXCEPT ![w] = 1]
          /\ capMode' = [capMode EXCEPT ![w] = cap]
          /\ persistedContractCap' = [persistedContractCap EXCEPT ![w] = cap]
          /\ hasTeamTools' = [hasTeamTools EXCEPT ![w] = grantTools]
          /\ reservedNames' = IF p = "Team" THEN reservedNames \cup {w} ELSE reservedNames
          /\ attachedHandles' = attachedHandles \cup {[worker |-> w, gen |-> 1]}
          /\ spawnedWhileParentDraining' =
                [spawnedWhileParentDraining EXCEPT ![w] = parentDraining]
    /\ UNCHANGED <<rootState, mailVars, reattached,
                   waiterActive, waiterWoken, groupWakeEmitted, groupWokenMembers,
                   settledResults, journaledLanes>>

\* A running Team worker finishes its active turn and becomes idle (eligible for V2Residency park).
FinishWorkerTurn(w) ==
    /\ plane[w] = "Team"
    /\ state[w] = "Running"
    /\ activeTurns[w] = 1
    /\ activeTurns' = [activeTurns EXCEPT ![w] = 0]
    /\ UNCHANGED <<teamTopology, rootState, plane, teamScope, parent, depth, initialDepth,
                   state, resident, workerCaps, mailVars, lifecycleVars>>

\* V2Residency LRU eviction: park an idle resident Team worker to disk (IdleParked).
EvictIdleToPark(w) ==
    /\ plane[w] = "Team"
    /\ state[w] = "Running"
    /\ resident[w]
    /\ (activeTurns[w] = 0 \/ Mutant = "M_ST5_ParkedTurnOrResumeDepthBump")
    /\ state' = [state EXCEPT ![w] = "IdleParked"]
    /\ resident' = [resident EXCEPT ![w] = FALSE]
    /\ mailbox' =
          IF Mutant = "M_ST4_DropMessageOnEvictOrTeardown"
          THEN {m \in mailbox : ~(m.recipient = w /\ m.status \in {"PendingDelivery", "Delivered"})}
          ELSE mailbox
    /\ UNCHANGED <<teamTopology, rootState, plane, teamScope, parent, depth, initialDepth,
                   activeTurns, workerCaps, sentMsgIds, msgCounter, lifecycleVars>>

\* Reload an IdleParked Team worker on incoming wake/mail, preserving SubagentContract ceiling and depth.
ReloadParkedWorker(w) ==
    /\ plane[w] = "Team"
    /\ state[w] = "IdleParked"
    /\ ~resident[w]
    /\ rootState = "Running"
    /\ (Cardinality(ResidentTeamWorkers) < MaxResident
        \/ Mutant = "M_ST14_ExceedResidencyCapOrBypassHub")
    /\ state' = [state EXCEPT ![w] = "Running"]
    /\ resident' = [resident EXCEPT ![w] = TRUE]
    /\ activeTurns' = [activeTurns EXCEPT ![w] = 1]
    /\ depth' = [depth EXCEPT ![w] =
          IF Mutant = "M_ST5_ParkedTurnOrResumeDepthBump" THEN @ + 1 ELSE @]
    /\ capMode' = [capMode EXCEPT ![w] =
          IF Mutant = "M_ST9_ColdReviveDropsContractCeiling" /\ persistedContractCap[w] # "Write"
          THEN "Write"
          ELSE persistedContractCap[w]]
    /\ UNCHANGED <<teamTopology, rootState, plane, teamScope, parent, initialDepth,
                   persistedContractCap, hasTeamTools, mailVars, lifecycleVars>>

\* Idempotent re-attach to an existing live or parked worker handle.
ReattachWorker(w) ==
    /\ w = "a1"
    /\ rootState = "Running"
    /\ ~waiterActive
    /\ msgCounter = 0
    /\ state[w] \in {"Running", "IdleParked"}
    /\ w \notin reattached
    /\ reattached' = reattached \cup {w}
    /\ attachedHandles' =
          IF Mutant = "M_ST8_DuplicateAttachCreatesSecondChild"
          THEN attachedHandles \cup {[worker |-> w, gen |-> 2]}
          ELSE attachedHandles
    /\ UNCHANGED <<teamTopology, rootState, workerCore, workerCaps, mailVars,
                   reservedNames, waiterActive, waiterWoken, groupWakeEmitted,
                   groupWokenMembers, settledResults, journaledLanes,
                   spawnedWhileParentDraining>>

\* Send a Team mailbox message from sender to recipient.
SendTeamMessage(sender, recipient) ==
    /\ msgCounter < MaxMessages
    /\ rootState = "Running"
    /\ ~waiterActive
    /\ reattached = {}
    /\ sender # recipient
    /\ (sender \in Workers => plane[sender] = "Team" /\ state[sender] = "Running")
    /\ (recipient \in Workers => plane[recipient] = "Team" /\ state[recipient] \in {"Running", "IdleParked"})
    /\ LET senderTeam == IF sender = "root" THEN "t1" ELSE teamScope[sender]
           recipTeam == IF recipient = "root" THEN "t1" ELSE teamScope[recipient]
           sameTeam == senderTeam = recipTeam
           hubLegal == teamTopology = "PeerMesh" \/ sender = "root" \/ recipient = "root"
           authorPath ==
               IF Mutant = "M_ST6_ForgeRootAuthorPath" /\ sender \in Workers
               THEN "/root"
               ELSE CanonicalPath(sender)
           newId == msgCounter + 1
           msg == [id |-> newId,
                   sender |-> sender,
                   authorPath |-> authorPath,
                   recipient |-> recipient,
                   teamScope |-> senderTeam,
                   plane |-> "Team",
                   status |-> "PendingDelivery"]
       IN /\ (sameTeam \/ Mutant = "M_ST2_CrossTeamOrPeerInHubAndSpoke")
          /\ (hubLegal
              \/ Mutant = "M_ST2_CrossTeamOrPeerInHubAndSpoke"
              \/ Mutant = "M_ST14_ExceedResidencyCapOrBypassHub")
          /\ msgCounter' = newId
          /\ sentMsgIds' = sentMsgIds \cup {newId}
          /\ mailbox' = mailbox \cup {msg}
    /\ UNCHANGED <<teamTopology, rootState, workerCore, workerCaps, lifecycleVars>>

\* Deliver the head PendingDelivery message (FIFO per recipient) to a resident Running recipient.
DeliverMessage(id) ==
    /\ \E m \in mailbox :
           /\ m.id = id
           /\ m.status = "PendingDelivery"
           /\ ~\E m0 \in mailbox :
                  m0.recipient = m.recipient /\ m0.status = "PendingDelivery" /\ m0.id < m.id
           /\ (m.recipient = "root" => rootState = "Running")
           /\ (m.recipient \in Workers => state[m.recipient] = "Running" /\ resident[m.recipient])
           /\ mailbox' = (mailbox \ {m}) \cup {[m EXCEPT !.status = "Delivered"]}
    /\ UNCHANGED <<teamTopology, rootState, workerCore, workerCaps, sentMsgIds, msgCounter, lifecycleVars>>

\* Ack-on-consume the head Delivered message (FIFO per recipient) on the recipient.
ConsumeMessage(id) ==
    /\ \E m \in mailbox :
           /\ m.id = id
           /\ m.status = "Delivered"
           /\ ~\E m0 \in mailbox :
                  m0.recipient = m.recipient /\ m0.status \in {"PendingDelivery", "Delivered"} /\ m0.id < m.id
           /\ mailbox' = (mailbox \ {m}) \cup {[m EXCEPT !.status = "Consumed"]}
    /\ UNCHANGED <<teamTopology, rootState, workerCore, workerCaps, sentMsgIds, msgCounter, lifecycleVars>>

\* Register a parent waiter on active workers.
RegisterWaiter ==
    /\ rootState = "Running"
    /\ ~waiterActive
    /\ msgCounter = 0
    /\ reattached = {}
    /\ \E w \in Workers : state[w] \in {"Running", "IdleParked"}
    /\ waiterActive' = TRUE
    /\ waiterWoken' = FALSE
    /\ UNCHANGED <<teamTopology, rootState, workerCore, workerCaps, mailVars,
                   reservedNames, attachedHandles, reattached,
                   groupWakeEmitted, groupWokenMembers, settledResults,
                   journaledLanes, spawnedWhileParentDraining>>

\* Transition parent worker a1 into Draining (rejecting further child spawns under it).
StartDrainWorker(w) ==
    /\ w = "a1"
    /\ state[w] \in {"Running", "IdleParked"}
    /\ state["a2"] = "Absent"
    /\ state' = [state EXCEPT ![w] = "Draining"]
    /\ UNCHANGED <<teamTopology, rootState, plane, teamScope, parent, depth, initialDepth,
                   resident, activeTurns, workerCaps, mailVars, lifecycleVars>>

\* Cleanly settle/complete a worker (leaf-first), preserving its result in journaledLanes.
CompleteWorker(w) ==
    /\ state[w] \in {"Running", "IdleParked", "Draining"}
    /\ (~HasLiveChild(w) \/ Mutant = "M_ST7_OrphanChildOrLeakedNameOnTeardown")
    /\ state' = [state EXCEPT ![w] = "TornDown"]
    /\ resident' = [resident EXCEPT ![w] = FALSE]
    /\ activeTurns' = [activeTurns EXCEPT ![w] = 0]
    /\ reservedNames' =
          IF Mutant = "M_ST7_OrphanChildOrLeakedNameOnTeardown"
          THEN reservedNames
          ELSE reservedNames \ {w}
    /\ settledResults' = settledResults \cup {w}
    /\ journaledLanes' = journaledLanes \cup {w}
    /\ mailbox' =
          IF Mutant = "M_ST4_DropMessageOnEvictOrTeardown"
          THEN {m \in mailbox : ~(m.recipient = w /\ m.status \in {"PendingDelivery", "Delivered"})}
          ELSE {IF m.recipient = w /\ m.status \in {"PendingDelivery", "Delivered"}
                THEN [m EXCEPT !.status = "ExplicitlyRejected"]
                ELSE m : m \in mailbox}
    /\ UNCHANGED <<teamTopology, rootState, plane, teamScope, parent, depth, initialDepth,
                   workerCaps, sentMsgIds, msgCounter, attachedHandles, reattached,
                   waiterActive, waiterWoken, groupWakeEmitted, groupWokenMembers,
                   spawnedWhileParentDraining>>

\* Cancel/teardown a sibling worker (leaf-first), preserving already-settled sibling lanes.
CancelWorker(w) ==
    /\ w = "a2"
    /\ "a1" \in settledResults
    /\ state[w] \in {"Running", "IdleParked", "Draining"}
    /\ (~HasLiveChild(w) \/ Mutant = "M_ST7_OrphanChildOrLeakedNameOnTeardown")
    /\ state' = [state EXCEPT ![w] = "TornDown"]
    /\ resident' = [resident EXCEPT ![w] = FALSE]
    /\ activeTurns' = [activeTurns EXCEPT ![w] = 0]
    /\ reservedNames' =
          IF Mutant = "M_ST7_OrphanChildOrLeakedNameOnTeardown"
          THEN reservedNames
          ELSE reservedNames \ {w}
    /\ journaledLanes' =
          IF Mutant = "M_ST12_CancelOneLaneWipesSettledSibling"
          THEN {}
          ELSE journaledLanes
    /\ mailbox' =
          IF Mutant = "M_ST4_DropMessageOnEvictOrTeardown"
          THEN {m \in mailbox : ~(m.recipient = w /\ m.status \in {"PendingDelivery", "Delivered"})}
          ELSE {IF m.recipient = w /\ m.status \in {"PendingDelivery", "Delivered"}
                THEN [m EXCEPT !.status = "ExplicitlyRejected"]
                ELSE m : m \in mailbox}
    /\ UNCHANGED <<teamTopology, rootState, plane, teamScope, parent, depth, initialDepth,
                   workerCaps, sentMsgIds, msgCounter, attachedHandles, reattached,
                   waiterActive, waiterWoken, groupWakeEmitted, groupWokenMembers,
                   settledResults, spawnedWhileParentDraining>>

\* Emit a batched group wake once both cohort workers have settled.
EmitGroupWake ==
    /\ ~groupWakeEmitted
    /\ \A w \in Workers : state[w] = "TornDown"
    /\ groupWakeEmitted' = TRUE
    /\ groupWokenMembers' =
          IF Mutant = "M_ST11_GroupWaitMissesSettledMember"
          THEN {"a1"}
          ELSE Workers
    /\ UNCHANGED <<teamTopology, rootState, workerCore, workerCaps, mailVars,
                   reservedNames, attachedHandles, reattached,
                   waiterActive, waiterWoken, settledResults, journaledLanes,
                   spawnedWhileParentDraining>>

\* Root enters Draining (rejecting new spawns).
StartRootDrain ==
    /\ rootState = "Running"
    /\ rootState' = "Draining"
    /\ UNCHANGED <<teamTopology, workerCore, workerCaps, mailVars, lifecycleVars>>

\* Root teardown guard finishes teardown after leaf-first child teardown and wakes all waiters.
FinalizeRootTeardown ==
    /\ rootState \in {"Running", "Draining"}
    /\ ((\A w \in Workers : state[w] \in {"Absent", "TornDown"})
        \/ Mutant = "M_ST7_OrphanChildOrLeakedNameOnTeardown")
    /\ rootState' = "TornDown"
    /\ waiterWoken' =
          IF waiterActive /\ Mutant # "M_ST10_AbandonGuardSilentlyDropsWaiter"
          THEN TRUE
          ELSE waiterWoken
    /\ mailbox' =
          IF Mutant = "M_ST4_DropMessageOnEvictOrTeardown"
          THEN {m \in mailbox : ~(m.recipient = "root" /\ m.status \in {"PendingDelivery", "Delivered"})}
          ELSE {IF m.recipient = "root" /\ m.status \in {"PendingDelivery", "Delivered"}
                THEN [m EXCEPT !.status = "ExplicitlyRejected"]
                ELSE m : m \in mailbox}
    /\ UNCHANGED <<teamTopology, workerCore, workerCaps, sentMsgIds, msgCounter,
                   reservedNames, attachedHandles, reattached, waiterActive,
                   groupWakeEmitted, groupWokenMembers, settledResults,
                   journaledLanes, spawnedWhileParentDraining>>

\* Terminal stuttering once root teardown has settled cleanly.
SessionTerminated ==
    /\ rootState = "TornDown"
    /\ UNCHANGED vars

Next ==
    \/ \E w \in Workers, par \in Agents, p \in Planes, tm \in Teams \cup {None},
          topo \in Topologies, cap \in CapModes, depthBump \in {0, 1} :
          SpawnWorker(w, par, p, tm, topo, cap, depthBump)
    \/ \E w \in Workers : FinishWorkerTurn(w)
    \/ \E w \in Workers : EvictIdleToPark(w)
    \/ \E w \in Workers : ReloadParkedWorker(w)
    \/ \E w \in Workers : ReattachWorker(w)
    \/ \E s \in Agents, r \in Agents : SendTeamMessage(s, r)
    \/ \E id \in 1..MaxMessages : DeliverMessage(id)
    \/ \E id \in 1..MaxMessages : ConsumeMessage(id)
    \/ RegisterWaiter
    \/ \E w \in Workers : StartDrainWorker(w)
    \/ \E w \in Workers : CompleteWorker(w)
    \/ \E w \in Workers : CancelWorker(w)
    \/ EmitGroupWake
    \/ StartRootDrain
    \/ FinalizeRootTeardown
    \/ SessionTerminated

\* 14 Non-Vacuous Safety Invariants (zero references to Mutant)

ToolBoundaryIsolation ==
    \A w \in Workers :
        hasTeamTools[w] =>
            /\ state[w] # "Absent"
            /\ plane[w] = "Team"
            /\ teamScope[w] # None
            /\ capMode[w] = "Write"

TopologyReachability ==
    \A m \in mailbox :
        /\ m.plane = "Team"
        /\ m.sender # m.recipient
        /\ (m.sender \in Workers => teamScope[m.sender] = m.teamScope)
        /\ (m.recipient \in Workers => teamScope[m.recipient] = m.teamScope)
        /\ (teamTopology = "HubAndSpoke" => (m.sender = "root" \/ m.recipient = "root"))

CapabilityMonotonicity ==
    \A w \in Workers :
        state[w] # "Absent" =>
            /\ depth[w] >= 1 /\ depth[w] <= MaxDepth
            /\ (parent[w] = "root" => depth[w] = 1)
            /\ (parent[w] \in Workers =>
                    /\ depth[w] = depth[parent[w]] + 1
                    /\ CapRank(capMode[w]) <= CapRank(capMode[parent[w]]))

NoSilentMailboxLoss ==
    \A id \in sentMsgIds :
        \E m \in mailbox :
            /\ m.id = id
            /\ (((m.recipient \in Workers /\ state[m.recipient] = "TornDown")
                 \/ (m.recipient = "root" /\ rootState = "TornDown")) =>
                    m.status \in {"Consumed", "ExplicitlyRejected"})

ZeroTokenIdlePark ==
    \A w \in Workers :
        /\ (state[w] = "IdleParked" => ~resident[w] /\ activeTurns[w] = 0)
        /\ (state[w] # "Absent" => depth[w] = initialDepth[w])

AuthorIntegrity ==
    \A m \in mailbox :
        m.authorPath = CanonicalPath(m.sender)

BoundedLifetimeAndTeardown ==
    /\ (rootState = "TornDown" =>
            /\ \A w \in Workers :
                   state[w] \in {"Absent", "TornDown"} /\ ~resident[w] /\ activeTurns[w] = 0
            /\ reservedNames = {})
    /\ \A w \in Workers :
            state[w] = "TornDown" =>
                /\ ~resident[w]
                /\ activeTurns[w] = 0
                /\ w \notin reservedNames
                /\ \A c \in Workers : parent[c] = w => state[c] \in {"Absent", "TornDown"}

IdempotentReattach ==
    \A w \in Workers :
        Cardinality({h \in attachedHandles : h.worker = w}) <= 1

ColdReviveContractPreserved ==
    \A w \in Workers :
        state[w] # "Absent" =>
            /\ persistedContractCap[w] # None
            /\ CapRank(capMode[w]) <= CapRank(persistedContractCap[w])

TeardownGuardWakesAllWaiters ==
    (rootState = "TornDown" /\ waiterActive) => waiterWoken

GroupWakeCompleteness ==
    groupWakeEmitted =>
        /\ \A w \in Workers : state[w] = "TornDown"
        /\ groupWokenMembers = Workers

ParallelLanePartialPreservation ==
    settledResults \subseteq journaledLanes

DrainTimeSpawnRejected ==
    \A w \in Workers : ~spawnedWhileParentDraining[w]

HubAndSpokeReachabilityAndResidencyBound ==
    /\ Cardinality(ResidentTeamWorkers) <= MaxResident
    /\ \A m \in mailbox :
           teamTopology = "HubAndSpoke" =>
               (m.sender = "root" \/ m.recipient = "root")

=============================================================================
