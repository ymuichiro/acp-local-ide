#!/usr/bin/env python3
"""Read-only diagnostics against the installed CLI and existing provider.

Not a GUI acceptance test. Prompts must name disposable fixtures. Permission
requests are rejected and question forms cancelled. Credentials are inherited,
never logged; no provider or HOME replacement is performed.
"""

import argparse
import asyncio
import json
import os
import time
from pathlib import Path


async def probe(args):
    records = []
    counter = 0
    pending = {}
    forms = []
    env = {
        k: v
        for k, v in os.environ.items()
        if not k.upper().startswith("COPILOT_ALLOW_ALL")
        and k.upper() not in {"COPILOT_ASSISTED_APPROVAL", "NODE_OPTIONS", "NODE_PATH"}
    }
    process = await asyncio.create_subprocess_exec(
        args.cli,
        "--acp",
        "--stdio",
        cwd=args.workspace,
        env=env,
        stdin=asyncio.subprocess.PIPE,
        stdout=asyncio.subprocess.PIPE,
        stderr=asyncio.subprocess.DEVNULL,
        limit=4 * 1024 * 1024,
    )

    stdin, stdout = process.stdin, process.stdout
    assert stdin is not None and stdout is not None  # Both streams use PIPE.

    async def send(value):
        stdin.write((json.dumps(value) + "\n").encode())
        await stdin.drain()

    async def read():
        while line := await stdout.readline():
            value = json.loads(line)
            if "id" in value and "method" not in value:
                future = pending.pop(value["id"], None)
                if future and not future.done():
                    future.set_result(value)
            elif "method" in value:
                method = value["method"]
                params = value.get("params", {})
                if method == "session/update":
                    update = params.get("update", {})
                    records.append(
                        {"at": time.time(), "method": method, "update": update}
                    )
                elif method == "elicitation/create":
                    forms.append(
                        {
                            "mode": params.get("mode"),
                            "schema": params.get("requestedSchema"),
                        }
                    )
                    await send(
                        {
                            "jsonrpc": "2.0",
                            "id": value["id"],
                            "result": {"action": "cancel"},
                        }
                    )
                elif method == "session/request_permission":
                    records.append(
                        {"at": time.time(), "method": method, "decision": "cancelled"}
                    )
                    await send(
                        {
                            "jsonrpc": "2.0",
                            "id": value["id"],
                            "result": {"outcome": {"outcome": "cancelled"}},
                        }
                    )
                elif "id" in value:
                    await send(
                        {
                            "jsonrpc": "2.0",
                            "id": value["id"],
                            "error": {
                                "code": -32601,
                                "message": "Diagnostic client does not implement this method",
                            },
                        }
                    )

    async def request(method, params, timeout=30):
        nonlocal counter
        counter += 1
        future = asyncio.get_running_loop().create_future()
        pending[counter] = future
        await send(
            {"jsonrpc": "2.0", "id": counter, "method": method, "params": params}
        )
        return await asyncio.wait_for(future, timeout)

    reader = asyncio.create_task(read())
    result = {"lane": "P", "provider": "real-configured", "guiAcceptance": False}
    try:
        result["initialize"] = await request(
            "initialize",
            {
                "protocolVersion": 1,
                "clientCapabilities": {"elicitation": {"form": {}}},
                "clientInfo": {
                    "name": "acp-local-ide-final-diagnostic",
                    "version": "1",
                },
            },
        )
        opened = await request(
            "session/new", {"cwd": str(args.workspace.resolve()), "mcpServers": []}
        )
        result["newSession"] = opened
        session = opened.get("result", {}).get("sessionId")
        if args.prompt and session:
            result["promptResult"] = await request(
                "session/prompt",
                {
                    "sessionId": session,
                    "prompt": [{"type": "text", "text": args.prompt}],
                },
                150,
            )
        if args.method and session:
            params = json.loads(args.params)
            params["sessionId"] = session
            result["methodResult"] = await request(args.method, params, 45)
        await asyncio.sleep(0.3)
        result["forms"] = forms
        result["events"] = records
    except Exception as error:
        result["errorType"] = type(error).__name__
    finally:
        stdin.close()
        try:
            await asyncio.wait_for(process.wait(), 8)
        except TimeoutError:
            process.terminate()
            await process.wait()
        reader.cancel()
        await asyncio.gather(reader, return_exceptions=True)
        args.output.parent.mkdir(parents=True, exist_ok=True)
        fd = os.open(args.output, os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o600)
        with os.fdopen(fd, "w") as output:
            json.dump(result, output, ensure_ascii=False, indent=2)
            output.write("\n")
    print(
        json.dumps(
            {
                "output": str(args.output),
                "forms": len(forms),
                "events": len(records),
                "errorType": result.get("errorType"),
            }
        )
    )


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--cli", required=True)
    parser.add_argument("--workspace", required=True, type=Path)
    parser.add_argument("--output", required=True, type=Path)
    parser.add_argument("--prompt")
    parser.add_argument("--method")
    parser.add_argument("--params", default="{}")
    asyncio.run(probe(parser.parse_args()))
