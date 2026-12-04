#!/usr/bin/env python3
"""Snapshot controlled final-E2E events without credentials or tool payloads."""

import argparse
import collections
import hashlib
import json
import sqlite3
from pathlib import Path


def snapshot(manifest_path, label):
    out = manifest_path.parent
    manifest = json.loads(manifest_path.read_text())
    database = Path(manifest["data"]) / "acp-local-ide.sqlite3"
    connection = sqlite3.connect(database.as_uri() + "?mode=ro", uri=True)
    records = []
    texts = collections.defaultdict(str)
    commands = None
    for cursor, kind, raw in connection.execute(
        "select cursor,kind,payload from events order by cursor"
    ):
        value = json.loads(raw)
        data = value.get("data", {})
        record = {
            k: value[k]
            for k in ["at", "sessionId", "epoch", "rowId", "turn", "type"]
            if k in value
        }
        record["cursor"] = cursor
        if kind == "user":
            record["data"] = {
                "text": data.get("text"),
                "imageCount": len(data.get("images", [])),
                "references": data.get("references", []),
                "operationId": data.get("operationId"),
            }
        elif kind == "update":
            update = data.get("sessionUpdate")
            record["update"] = update
            if update == "agent_message_chunk":
                record["content"] = data.get("content")
                if data.get("content", {}).get("type") == "text":
                    texts[(value.get("rowId"), value.get("turn"))] += data[
                        "content"
                    ].get("text", "")
            elif update in ["tool_call", "tool_call_update"]:
                record["tool"] = {
                    k: data.get(k)
                    for k in ["toolCallId", "title", "kind", "status"]
                    if k in data
                }
            elif update in [
                "plan",
                "config_option_update",
                "current_mode_update",
                "available_commands_update",
            ]:
                record["data"] = data
                if update == "available_commands_update":
                    commands = data.get("availableCommands")
        elif kind in [
            "turn_end",
            "turn_error",
            "config_requested",
            "config_confirmed",
            "config_unknown",
        ]:
            record["data"] = data
        records.append(record)
    path = out / f"events-{label}.jsonl"
    with path.open("w") as file:
        file.writelines(json.dumps(row, ensure_ascii=False) + "\n" for row in records)
    path.chmod(0o600)
    summary = {
        "eventCount": len(records),
        "kinds": dict(collections.Counter(row["type"] for row in records)),
        "updates": dict(
            collections.Counter(row["update"] for row in records if "update" in row)
        ),
        "assistantTurns": [
            {"rowId": key[0], "turn": key[1], "text": text}
            for key, text in texts.items()
        ],
        "commands": commands,
        "eventsSha256": hashlib.sha256(path.read_bytes()).hexdigest(),
    }
    target = out / f"event-summary-{label}.json"
    target.write_text(json.dumps(summary, ensure_ascii=False, indent=2) + "\n")
    target.chmod(0o600)
    print(json.dumps({key: summary[key] for key in ["eventCount", "kinds", "updates"]}))


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("manifest", type=Path)
    parser.add_argument("label")
    args = parser.parse_args()
    if not args.label.replace("-", "").replace("_", "").isalnum():
        parser.error("label must be an identifier")
    snapshot(args.manifest, args.label)
