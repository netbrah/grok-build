from common import Violation, fields, numbers, strings


CAP_RANK = {"ReadOnly": 1, "Plan": 2, "Write": 3}
VALID_PLANES = {"StatelessTask", "Team"}
VALID_TOPOLOGIES = {"HubAndSpoke", "PeerMesh"}


def _check_bool(value, name):
    if type(value) is not bool:
        raise ValueError(f"expected boolean {name}")


def _canonical_path(agent_id):
    return "/root" if agent_id == "root" else f"/root/{agent_id}"


def _has_live_child(workers, parent_id):
    return any(
        worker["parent"] == parent_id and worker["state"] != "TornDown"
        for worker in workers.values()
    )


def _resident_team_count(workers):
    return sum(
        1
        for worker in workers.values()
        if worker["plane"] == "Team" and worker["resident"]
    )


def subagent_topology(events):
    topology = "HubAndSpoke"
    max_depth = 2
    max_resident = 4
    root_team = "t1"
    root_state = "Running"

    workers = {}
    mailbox = {}
    recipient_queues = {}
    reserved_names = set()
    waiters = {}
    groups = {}
    settled_results = set()
    journaled_lanes = set()
    observed_any = False

    for event in events:
        if not isinstance(event, dict) or "op" not in event:
            raise ValueError("missing op")
        op = event["op"]
        observed_any = True

        if op == "config":
            _, topo, m_depth, m_res, r_team = fields(
                event, "op", "topology", "max_depth", "max_resident", "root_team"
            )
            if topo not in VALID_TOPOLOGIES:
                raise ValueError("invalid topology")
            numbers(m_depth, m_res)
            strings(r_team)
            if m_depth < 1 or m_res < 1 or workers:
                raise ValueError("invalid config timing or bounds")
            topology = topo
            max_depth = m_depth
            max_resident = m_res
            root_team = r_team

        elif op == "spawn":
            (
                _,
                worker_id,
                parent_id,
                plane,
                team_scope,
                cap_mode,
                depth,
                has_team_tools,
                group_id,
            ) = fields(
                event,
                "op",
                "worker",
                "parent",
                "plane",
                "team_scope",
                "cap_mode",
                "depth",
                "has_team_tools",
                "group_id",
            )
            strings(worker_id, parent_id)
            if worker_id == "root" or worker_id in workers:
                raise ValueError("invalid or duplicate worker id")
            if plane not in VALID_PLANES:
                raise ValueError("invalid plane")
            if cap_mode not in CAP_RANK:
                raise ValueError("invalid cap_mode")
            numbers(depth)
            _check_bool(has_team_tools, "has_team_tools")
            if team_scope is not None:
                strings(team_scope)
            if group_id is not None:
                strings(group_id)

            if parent_id == "root":
                parent_draining = root_state in ("Draining", "TornDown")
                parent_cap = "Write"
                expected_depth = 1
            else:
                if parent_id not in workers:
                    raise ValueError("unknown parent worker")
                parent = workers[parent_id]
                parent_draining = parent["state"] in ("Draining", "TornDown")
                parent_cap = parent["cap_mode"]
                expected_depth = parent["depth"] + 1

            if parent_draining:
                raise Violation("DrainTimeSpawnRejected")
            if (
                depth < 1
                or depth > max_depth
                or depth != expected_depth
                or CAP_RANK[cap_mode] > CAP_RANK[parent_cap]
            ):
                raise Violation("CapabilityMonotonicity")
            if has_team_tools and not (
                plane == "Team" and team_scope is not None and cap_mode == "Write"
            ):
                raise Violation("ToolBoundaryIsolation")
            if plane == "Team" and team_scope is None:
                raise ValueError("Team worker requires team_scope")
            if plane == "StatelessTask" and team_scope is not None:
                raise ValueError("StatelessTask worker must not carry team_scope")
            if plane == "Team" and _resident_team_count(workers) + 1 > max_resident:
                raise Violation("HubAndSpokeReachabilityAndResidencyBound")

            workers[worker_id] = {
                "parent": parent_id,
                "plane": plane,
                "team_scope": team_scope,
                "cap_mode": cap_mode,
                "persisted_contract_cap": cap_mode,
                "depth": depth,
                "initial_depth": depth,
                "state": "Running",
                "resident": True,
                "active_turns": 1,
                "has_team_tools": has_team_tools,
                "group_id": group_id,
            }
            if plane == "Team":
                reserved_names.add(worker_id)
            if group_id is not None:
                groups.setdefault(group_id, set()).add(worker_id)

        elif op == "finish_turn":
            _, worker_id = fields(event, "op", "worker")
            strings(worker_id)
            if worker_id not in workers or workers[worker_id]["state"] != "Running":
                raise ValueError("finish_turn requires Running worker")
            workers[worker_id]["active_turns"] = 0

        elif op == "evict":
            _, worker_id, active_turns, dropped = fields(
                event, "op", "worker", "active_turns", "dropped_msg_ids"
            )
            strings(worker_id)
            numbers(active_turns)
            if not isinstance(dropped, list):
                raise ValueError("dropped_msg_ids must be a list")
            strings(*dropped)
            if worker_id not in workers:
                raise ValueError("unknown worker on evict")
            worker = workers[worker_id]
            if worker["plane"] != "Team" or worker["state"] != "Running" or not worker["resident"]:
                raise ValueError("evict requires resident Running Team worker")
            if active_turns != 0 or worker["active_turns"] != 0:
                raise Violation("ZeroTokenIdlePark")
            if dropped:
                raise Violation("NoSilentMailboxLoss")
            worker["state"] = "IdleParked"
            worker["resident"] = False

        elif op == "reload":
            _, worker_id, depth, cap_mode = fields(
                event, "op", "worker", "depth", "cap_mode"
            )
            strings(worker_id)
            numbers(depth)
            if cap_mode not in CAP_RANK:
                raise ValueError("invalid cap_mode on reload")
            if worker_id not in workers:
                raise ValueError("unknown worker on reload")
            worker = workers[worker_id]
            if worker["plane"] != "Team" or worker["state"] != "IdleParked" or worker["resident"]:
                raise ValueError("reload requires IdleParked non-resident Team worker")
            if depth != worker["initial_depth"]:
                raise Violation("ZeroTokenIdlePark")
            if CAP_RANK[cap_mode] > CAP_RANK[worker["persisted_contract_cap"]]:
                raise Violation("ColdReviveContractPreserved")
            if _resident_team_count(workers) + 1 > max_resident:
                raise Violation("HubAndSpokeReachabilityAndResidencyBound")
            worker["state"] = "Running"
            worker["resident"] = True
            worker["active_turns"] = 1
            worker["cap_mode"] = cap_mode

        elif op == "reattach":
            _, worker_id, handle_count = fields(event, "op", "worker", "handle_count")
            strings(worker_id)
            numbers(handle_count)
            if worker_id not in workers or workers[worker_id]["state"] not in ("Running", "IdleParked"):
                raise ValueError("reattach requires live or parked worker")
            if handle_count > 1:
                raise Violation("IdempotentReattach")

        elif op == "send":
            _, msg_id, sender, author_path, recipient, team_scope, plane = fields(
                event,
                "op",
                "msg_id",
                "sender",
                "author_path",
                "recipient",
                "team_scope",
                "plane",
            )
            strings(msg_id, sender, author_path, recipient, team_scope)
            if msg_id in mailbox:
                raise ValueError("duplicate msg_id")
            if plane not in VALID_PLANES:
                raise ValueError("invalid plane on send")
            if sender != "root" and sender not in workers:
                raise ValueError("unknown sender")
            if recipient != "root" and recipient not in workers:
                raise ValueError("unknown recipient")
            if root_state == "TornDown":
                raise Violation("BoundedLifetimeAndTeardown")
            if sender != "root" and workers[sender]["state"] != "Running":
                raise Violation("BoundedLifetimeAndTeardown")
            if recipient != "root" and workers[recipient]["state"] not in ("Running", "IdleParked"):
                raise Violation("BoundedLifetimeAndTeardown")
            if author_path != _canonical_path(sender):
                raise Violation("AuthorIntegrity")
            sender_team = root_team if sender == "root" else workers[sender]["team_scope"]
            recip_team = root_team if recipient == "root" else workers[recipient]["team_scope"]
            if (
                plane != "Team"
                or sender == recipient
                or sender_team != team_scope
                or recip_team != team_scope
                or (topology == "HubAndSpoke" and "root" not in (sender, recipient))
            ):
                raise Violation("TopologyReachability")
            mailbox[msg_id] = {
                "sender": sender,
                "author_path": author_path,
                "recipient": recipient,
                "team_scope": team_scope,
                "status": "PendingDelivery",
            }
            recipient_queues.setdefault(recipient, []).append(msg_id)

        elif op == "deliver":
            _, msg_id = fields(event, "op", "msg_id")
            strings(msg_id)
            if msg_id not in mailbox or mailbox[msg_id]["status"] != "PendingDelivery":
                raise ValueError("deliver requires PendingDelivery message")
            recip = mailbox[msg_id]["recipient"]
            if recip == "root" and root_state != "Running":
                raise Violation("BoundedLifetimeAndTeardown")
            if recip != "root" and (
                workers[recip]["state"] != "Running" or not workers[recip]["resident"]
            ):
                raise ValueError("deliver requires resident Running recipient")
            queue = recipient_queues.get(recip, [])
            for earlier_id in queue:
                if earlier_id == msg_id:
                    break
                if mailbox[earlier_id]["status"] == "PendingDelivery":
                    raise Violation("NoSilentMailboxLoss")
            mailbox[msg_id]["status"] = "Delivered"

        elif op == "consume":
            _, msg_id = fields(event, "op", "msg_id")
            strings(msg_id)
            if msg_id not in mailbox or mailbox[msg_id]["status"] != "Delivered":
                raise ValueError("consume requires Delivered message")
            recip = mailbox[msg_id]["recipient"]
            queue = recipient_queues.get(recip, [])
            for earlier_id in queue:
                if earlier_id == msg_id:
                    break
                if mailbox[earlier_id]["status"] in ("PendingDelivery", "Delivered"):
                    raise Violation("NoSilentMailboxLoss")
            mailbox[msg_id]["status"] = "Consumed"

        elif op == "register_waiter":
            _, waiter_id, targets = fields(event, "op", "waiter_id", "targets")
            strings(waiter_id)
            if not isinstance(targets, list) or not targets:
                raise ValueError("targets must be nonempty list")
            strings(*targets)
            if waiter_id in waiters:
                raise ValueError("duplicate waiter_id")
            waiters[waiter_id] = {"targets": list(targets), "woken": False}

        elif op == "drain":
            _, target = fields(event, "op", "target")
            strings(target)
            if target == "root":
                if root_state != "Running":
                    raise ValueError("root already draining or torn down")
                root_state = "Draining"
            else:
                if target not in workers or workers[target]["state"] not in ("Running", "IdleParked"):
                    raise ValueError("drain requires live or parked worker")
                workers[target]["state"] = "Draining"

        elif op in ("complete", "cancel"):
            _, worker_id, observed_lanes, released_name, rejected_ids, dropped_ids = fields(
                event,
                "op",
                "worker",
                "journaled_lanes",
                "released_name",
                "rejected_msg_ids",
                "dropped_msg_ids",
            )
            strings(worker_id)
            _check_bool(released_name, "released_name")
            if (
                not isinstance(observed_lanes, list)
                or not isinstance(rejected_ids, list)
                or not isinstance(dropped_ids, list)
            ):
                raise ValueError("lane and message id fields must be lists")
            strings(*observed_lanes)
            strings(*rejected_ids)
            strings(*dropped_ids)
            if worker_id not in workers:
                raise ValueError("unknown worker on teardown")
            worker = workers[worker_id]
            if worker["state"] == "TornDown":
                raise ValueError("worker already torn down")
            if _has_live_child(workers, worker_id):
                raise Violation("BoundedLifetimeAndTeardown")
            if worker["plane"] == "Team" and not released_name:
                raise Violation("BoundedLifetimeAndTeardown")
            if dropped_ids:
                raise Violation("NoSilentMailboxLoss")

            unread_for_worker = {
                mid
                for mid, msg in mailbox.items()
                if msg["recipient"] == worker_id
                and msg["status"] in ("PendingDelivery", "Delivered")
            }
            if not unread_for_worker.issubset(set(rejected_ids)):
                raise Violation("NoSilentMailboxLoss")
            for mid in unread_for_worker:
                mailbox[mid]["status"] = "ExplicitlyRejected"

            worker["state"] = "TornDown"
            worker["resident"] = False
            worker["active_turns"] = 0
            reserved_names.discard(worker_id)

            if op == "complete":
                settled_results.add(worker_id)
            journaled_lanes = set(observed_lanes)
            if not settled_results.issubset(journaled_lanes):
                raise Violation("ParallelLanePartialPreservation")

        elif op == "group_wake":
            _, group_id, woken_members = fields(event, "op", "group_id", "woken_members")
            strings(group_id)
            if not isinstance(woken_members, list):
                raise ValueError("woken_members must be a list")
            strings(*woken_members)
            if group_id not in groups:
                raise ValueError("unknown group_id")
            expected = groups[group_id]
            if (
                any(workers[member]["state"] != "TornDown" for member in expected)
                or set(woken_members) != expected
            ):
                raise Violation("GroupWakeCompleteness")

        elif op == "teardown_root":
            if "rejected_msg_ids" in event:
                _, woken_waiters, remaining_names, rejected_root_ids = fields(
                    event, "op", "woken_waiters", "remaining_names", "rejected_msg_ids"
                )
                if not isinstance(rejected_root_ids, list):
                    raise ValueError("rejected_msg_ids must be a list")
                strings(*rejected_root_ids)
            else:
                _, woken_waiters, remaining_names = fields(
                    event, "op", "woken_waiters", "remaining_names"
                )
                rejected_root_ids = []
            if not isinstance(woken_waiters, list) or not isinstance(remaining_names, list):
                raise ValueError("woken_waiters and remaining_names must be lists")
            strings(*woken_waiters)
            strings(*remaining_names)
            if root_state == "TornDown":
                raise ValueError("root already torn down")
            if (
                any(worker["state"] != "TornDown" for worker in workers.values())
                or remaining_names
                or reserved_names
            ):
                raise Violation("BoundedLifetimeAndTeardown")
            unread_for_root = {
                mid
                for mid, msg in mailbox.items()
                if msg["recipient"] == "root"
                and msg["status"] in ("PendingDelivery", "Delivered")
            }
            if not unread_for_root.issubset(set(rejected_root_ids)):
                raise Violation("NoSilentMailboxLoss")
            for mid in unread_for_root:
                mailbox[mid]["status"] = "ExplicitlyRejected"
            for waiter_id in woken_waiters:
                if waiter_id in waiters:
                    waiters[waiter_id]["woken"] = True
            if any(not waiter["woken"] for waiter in waiters.values()):
                raise Violation("TeardownGuardWakesAllWaiters")
            root_state = "TornDown"

        else:
            raise ValueError(f"unknown SubagentTopology op {op}")

    if not observed_any:
        raise ValueError("empty SubagentTopology trace")
