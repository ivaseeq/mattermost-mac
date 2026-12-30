"""Audit route eligibility in the December macOS active pilot receipt."""

import argparse
from collections import Counter
import json
from pathlib import Path


def audit(events, receipts):
    posts = {
        item["marker"]: (channel, item["thread"], item["id"])
        for channel, page in receipts.items()
        for item in page["receipts"]
    }
    if len(posts) != sum(len(page["receipts"]) for page in receipts.values()):
        raise ValueError("Duplicate server marker")
    if len({post[2] for post in posts.values()}) != len(posts):
        raise ValueError("Duplicate server post ID")

    transitions = {
        (event["cycle"], event["kind"]): event
        for event in events
        if "trigger_min" in event
    }
    counts = Counter()
    result = []
    for event in events:
        if event["kind"] != "peer":
            continue
        cycle, offset, route = event["cycle"], event["offset"], event["room"]
        marker = f"ACTIVE-{cycle:02d}-{offset:02d}"
        channel, is_thread, post_id = posts[marker]
        if not event["accepted"] or (channel, is_thread) != ("B" if route == "thread" else route, route == "thread"):
            raise ValueError(f"Server receipt does not match observer route for {marker}")

        # These are the measured actions that remove the destination in
        # this schedule. A docked thread leaves B present, but introduces
        # the Inbox overlay and a different channel history context.
        hides = {
            11: (cycle, "thread-close"),
            15: (cycle, "channel-A"),
            19: (cycle + 1, "channel-B"),
        }.get(offset)
        route_change = transitions.get(hides)
        later = {11: "thread-open", 15: "channel-B", 19: "channel-A"}.get(offset)
        witness = transitions.get((cycle + 1, later), {})
        # Two top-level posts in B precede offsets 13 and 15 each round.
        # Folded thread replies are excluded from the anchored history.
        anchor_ordinal = 4 * (cycle - 1) + (3 if offset == 13 else 4) if offset in (13, 15) else None
        if event["positive"] is not None:
            if offset == 3 and transitions[(cycle, "thread-open")]["trigger_min"] <= event["positive"]:
                status = "seen_after_thread_open_dispatch"
            else:
                status = "seen"
        elif route_change and route_change["trigger_min"] <= event["last_negative"]:
            status = "destination_changed"
        elif offset == 3 and transitions[(cycle, "thread-open")]["trigger_min"] <= event["last_negative"]:
            status = "overlay_and_context_changed"
        elif anchor_ordinal is not None and anchor_ordinal > 30:
            status = "outside_anchored_history_page"
        else:
            status = "unresolved_in_same_view"
        counts[status] += 1
        result.append({
            "marker": marker, "post_id": post_id, "route": route, "offset": offset,
            "status": status, "anchor_ordinal": anchor_ordinal,
            "later_ax_witness": bool(later and witness.get("positive") is not None),
        })
    if {entry["marker"] for entry in result} != set(posts) or len(result) != len(posts):
        raise ValueError("Server and observer marker sets differ")
    return {"counts": dict(counts), "posts": result}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("events", type=Path)
    parser.add_argument("readback", type=Path)
    args = parser.parse_args()
    events = [json.loads(line) for line in args.events.read_text().splitlines()]
    print(json.dumps(audit(events, json.loads(args.readback.read_text())), indent=2))


if __name__ == "__main__":
    main()
