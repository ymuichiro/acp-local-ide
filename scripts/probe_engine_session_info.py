#!/usr/bin/env python3
"""Run isolated Rust-engine Copilot probes, with an opt-in bounded model test.

The sandbox and provider are temporary. Only fixed stages and counts are
recorded; session IDs, paths, command output and credentials are not logged.
"""

import argparse
import json
import os
import platform
import re
import shutil
import signal
import statistics
import subprocess
import sys
import tempfile
from pathlib import Path
from urllib.parse import urlparse

from probe_copilot_image_replay import IMAGE
from probe_copilot_interactions import Recorder
from probe_copilot_multi_session import MARKERS, MODEL, NoModelGate
from probe_copilot_tool_provider import SyntheticProvider
from probe_openai_gate import ModelGate
from probe_safety import node_root_for, open_private_log


def synthetic_request_count_ok(mode, attempts):
    if mode in {"synthetic_tool", "synthetic_image_replay"}:
        return attempts == 1
    if mode == "synthetic_tool_allow":
        return 3 <= attempts <= 4
    if mode in {"synthetic_tool_reused", "synthetic_tool_replay"}:
        return attempts == 2
    return False


def run(binary, output, mode="session_info", supervisor=None):
    root = Path(__file__).resolve().parent.parent
    binary = binary.resolve(strict=True)
    test_roots = [
        (root / "target" / profile / "deps").resolve()
        for profile in ("debug", "release")
    ]
    if (
        sys.platform != "darwin"
        or not any(binary.is_relative_to(path) for path in test_roots)
        or not binary.is_file()
        or not os.access(binary, os.X_OK)
    ):
        raise RuntimeError("a local macOS test binary is required")
    if supervisor is not None:
        supervisor = supervisor.resolve(strict=True)
        matches_profile = any(
            binary.is_relative_to((root / "target" / profile / "deps").resolve())
            and supervisor.is_relative_to((root / "target" / profile).resolve())
            for profile in ("debug", "release")
        )
        packaged_preview = (
            mode
            in {
                "capabilities",
                "synthetic_tool",
                "synthetic_tool_allow",
                "synthetic_tool_replay",
                "synthetic_image_replay",
                "reuse",
                "reuse_model",
                "benchmark_switch",
                "benchmark_switch_reverse",
            }
            and supervisor.is_relative_to((root / "target").resolve())
            and supervisor.name == "acp-local-ide-preview-app"
            and supervisor.parent.name == "MacOS"
            and supervisor.parent.parent.name == "Contents"
            and supervisor.parent.parent.parent.suffix == ".app"
        )
        if (
            mode
            not in {
                "capabilities",
                "synthetic_tool",
                "synthetic_tool_allow",
                "synthetic_tool_replay",
                "synthetic_image_replay",
                "reuse",
                "reuse_model",
                "benchmark_switch",
                "benchmark_switch_reverse",
            }
            or not (matches_profile or packaged_preview)
            or not supervisor.is_file()
            or not os.access(supervisor, os.X_OK)
        ):
            raise RuntimeError(
                "a local supervisor or preview and a supported mode are required"
            )
    if mode == "capabilities" and supervisor is None:
        raise RuntimeError("the capabilities probe requires a local supervisor")
    node, copilot = shutil.which("node"), shutil.which("copilot")
    if not node or not copilot:
        raise RuntimeError("Copilot and Node are required")
    node_root = node_root_for(node)
    recorder = Recorder(output)
    use_model = mode == "reuse_model"
    synthetic_tool = mode in {
        "synthetic_tool",
        "synthetic_tool_allow",
        "synthetic_tool_reused",
        "synthetic_tool_replay",
    }
    synthetic_image = mode == "synthetic_image_replay"
    benchmark = mode in {"benchmark_switch", "benchmark_switch_reverse"}
    recorder.record(
        event="probe_start",
        mode=mode,
        supervised=supervisor is not None,
        model_requests_permitted=2 if use_model else 0,
        output="structural_metadata_only",
    )
    if benchmark:
        cpu = subprocess.run(
            ["/usr/sbin/sysctl", "-n", "machdep.cpu.brand_string"],
            capture_output=True,
            text=True,
            timeout=5,
            check=True,
        ).stdout.strip()
        memory = subprocess.run(
            ["/usr/sbin/sysctl", "-n", "hw.memsize"],
            capture_output=True,
            text=True,
            timeout=5,
            check=True,
        ).stdout.strip()
        if not re.fullmatch(r"[A-Za-z0-9 ()-]{1,128}", cpu) or not memory.isdecimal():
            raise RuntimeError("benchmark host metadata unavailable")
        recorder.record(
            event="benchmark_environment",
            os=platform.mac_ver()[0],
            arch=platform.machine(),
            cpu=cpu,
            memory_bytes=int(memory),
            profile="release" if "release" in binary.parts else "debug",
            warmup_switches=3,
            samples_per_case=20,
        )
    key = None
    if use_model:
        key = os.environ.get("COPILOT_PROVIDER_API_KEY")
        provider = urlparse(os.environ.get("COPILOT_PROVIDER_BASE_URL", ""))
        if (
            not key
            or key != os.environ.get("OPENAI_API_KEY")
            or os.environ.get("COPILOT_PROVIDER_TYPE", "").lower() != "openai"
            or provider.scheme != "https"
            or provider.hostname != "api.openai.com"
        ):
            raise RuntimeError("official OpenAI provider is unavailable")
    # WorkspaceFiles opens each absolute ancestor without following links.
    # For the combined image/resource probe, use a private temporary child of
    # /private/tmp and deny other children below it. Only the /private/tmp
    # directory itself remains readable so that component walking can start;
    # directory entry names there are therefore not hidden from the process.
    temp_parent = "/private/tmp" if synthetic_image else None
    with tempfile.TemporaryDirectory(
        prefix="acp-engine-session-info-", dir=temp_parent
    ) as temporary:
        directory = Path(temporary).resolve()
        for name in ("home", "cache", "workspace"):
            (directory / name).mkdir()
        found = subprocess.run(
            ["/usr/bin/xcrun", "--find", "git"],
            stdin=subprocess.DEVNULL,
            stdout=subprocess.PIPE,
            stderr=subprocess.DEVNULL,
            timeout=10,
            check=True,
        )
        git = Path(found.stdout.decode("utf-8").strip())
        if not git.is_absolute() or not git.is_file():
            raise RuntimeError("Git unavailable")
        temporary_scope = '(subpath "/private/tmp")' if synthetic_image else ""
        temporary_parent_exception = (
            '(require-not (literal "/private/tmp"))' if synthetic_image else ""
        )
        policy = (
            "(version 1)(allow default)"
            '(deny network-outbound)(allow network-outbound (remote ip "localhost:*"))'
            '(deny file-write* (require-all (require-not (subpath (param "TASK_TEMP"))) '
            '(require-not (literal "/dev/null"))))'
            "(deny file-read-data (require-all "
            f'(require-any (subpath "/Users")(subpath "/Volumes")(subpath "/private/var/folders"){temporary_scope}) '
            '(require-not (subpath (param "TASK_TEMP"))) '
            f"{temporary_parent_exception}"
            '(require-not (subpath (param "NODE_ROOT"))) '
            '(require-not (literal (param "TEST_BINARY"))) '
            '(require-not (literal (param "SUPERVISOR_BINARY")))))'
        )
        observations, rejected, image_requests = [], [], []

        def record(**row):
            if row.get("event") == "openai_model_request_rejected":
                rejected.append(True)
            recorder.record(**row)

        def observe(body, ordinal):
            index = ordinal - 1
            if index not in (0, 1):
                raise RuntimeError("unexpected model request")
            item = {
                "index": ordinal,
                "own_marker_in_request": MARKERS[index].encode() in body,
                "other_marker_in_request": MARKERS[1 - index].encode() in body,
            }
            observations.append(item)
            recorder.record(event="model_input_markers", **item)

        def observe_image(body, _ordinal):
            image_requests.append(IMAGE in json.dumps(body, separators=(",", ":")))

        gate_context = (
            ModelGate(
                MODEL,
                key,
                record,
                max_requests=2,
                observe_request=observe,
                isolate_client_key=True,
            )
            if use_model
            else SyntheticProvider(
                record, tool_call=True, second_session=mode == "synthetic_tool_allow"
            )
            if synthetic_tool
            else SyntheticProvider(
                record, text_only=True, observe_request=observe_image
            )
            if synthetic_image
            else NoModelGate(record)
        )
        with gate_context as gate:
            gate_key = gate.client_key if use_model else gate.key
            env = {
                key: os.environ[key] for key in ("LANG", "LC_ALL") if key in os.environ
            }
            env.update(
                {
                    "HOME": str(directory / "home"),
                    "TMPDIR": str(directory),
                    "COPILOT_HOME": str(directory / "cli"),
                    "COPILOT_CACHE_HOME": str(directory / "cache"),
                    "XDG_CACHE_HOME": str(directory / "cache"),
                    "GH_PROMPT_DISABLED": "1",
                    "GH_NO_UPDATE_NOTIFIER": "1",
                    "NO_PROXY": "127.0.0.1,localhost",
                    "no_proxy": "127.0.0.1,localhost",
                    "COPILOT_PROVIDER_TYPE": "openai",
                    "COPILOT_PROVIDER_WIRE_API": "responses",
                    "COPILOT_PROVIDER_API_KEY": gate_key,
                    "OPENAI_API_KEY": gate_key,
                    "COPILOT_PROVIDER_BASE_URL": gate.base_url,
                    "PATH": os.pathsep.join(
                        [
                            str(git.parent),
                            str(node_root / "bin"),
                            "/opt/homebrew/bin",
                            "/usr/bin",
                            "/bin",
                        ]
                    ),
                }
            )
            flag = (
                "ACP_LOCAL_IDE_REUSE_MODEL_PROBE"
                if use_model
                else "ACP_LOCAL_IDE_SYNTHETIC_TOOL_PROBE"
                if synthetic_tool
                else "ACP_LOCAL_IDE_SYNTHETIC_IMAGE_REPLAY"
                if synthetic_image
                else "ACP_LOCAL_IDE_NO_MODEL_PROBE"
            )
            env[flag] = "1"
            if supervisor is not None:
                env["ACP_TEST_SUPERVISOR"] = str(supervisor)
            if mode in {"synthetic_tool_allow", "synthetic_tool_replay"}:
                env["ACP_LOCAL_IDE_SYNTHETIC_ALLOW"] = "1"
            if mode == "synthetic_tool_replay":
                env["ACP_LOCAL_IDE_SYNTHETIC_TOOL_REPLAY"] = "1"
            if mode == "benchmark_switch_reverse":
                env["ACP_LOCAL_IDE_BENCHMARK_REVERSE"] = "1"
            if benchmark:
                env["ACP_LOCAL_IDE_BENCHMARK_PHASES"] = "1"
            test_name = {
                "session_info": "engine::tests::real_copilot_session_info_through_engine",
                "reuse": "engine::tests::real_copilot_reuse_across_workspaces_through_engine",
                "reuse_model": "engine::tests::real_copilot_reuse_model_instructions_through_engine",
                "synthetic_tool": "engine::tests::real_copilot_synthetic_permission_through_engine",
                "synthetic_tool_allow": "engine::tests::real_copilot_synthetic_permission_through_engine",
                "synthetic_tool_replay": "engine::tests::real_copilot_synthetic_permission_through_engine",
                "synthetic_tool_reused": "engine::tests::real_copilot_reused_process_tool_targets_current_workspace",
                "synthetic_image_replay": "engine::tests::real_copilot_image_replay_through_engine",
                "benchmark_switch": "engine::tests::real_copilot_session_switch_benchmark",
                "benchmark_switch_reverse": "engine::tests::real_copilot_session_switch_benchmark",
                "empty_load": "engine::tests::real_copilot_empty_load_failure_preserves_local_session",
                "capabilities": "provider::tests::real_copilot_managed_help_version_without_model",
            }[mode]
            command = [
                "/usr/bin/sandbox-exec",
                "-p",
                policy,
                "-D",
                f"TASK_TEMP={directory}",
                "-D",
                f"NODE_ROOT={node_root}",
                "-D",
                f"TEST_BINARY={binary}",
                "-D",
                f"SUPERVISOR_BINARY={supervisor or binary}",
                str(binary),
                "--ignored",
                "--exact",
                test_name,
                "--nocapture",
            ]
            process = subprocess.Popen(
                command,
                cwd=directory / "workspace",
                env=env,
                stdin=subprocess.DEVNULL,
                stdout=subprocess.PIPE,
                stderr=subprocess.PIPE,
                start_new_session=True,
            )
            timed_out = False
            try:
                _, stderr = process.communicate(
                    timeout=150 if use_model or benchmark else 75
                )
            except subprocess.TimeoutExpired:
                timed_out = True
                os.killpg(process.pid, signal.SIGTERM)
                try:
                    _, stderr = process.communicate(timeout=3)
                except subprocess.TimeoutExpired:
                    os.killpg(process.pid, signal.SIGKILL)
                    _, stderr = process.communicate()
            samples = {"reuse": {}, "restart": {}}
            replay_observed = False
            replay_fields = set()
            replay_saved = False
            replay_sqlite = False
            replay_result = False
            replay_order = False
            image_observed = False
            image_content_order_observed = False
            resource_observed = False
            capabilities_observed = False
            for line in stderr.decode("utf-8", "replace").splitlines():
                if (
                    mode == "capabilities"
                    and line == "SUPERVISED_CAPABILITIES_STAGE completed"
                ):
                    if capabilities_observed:
                        raise RuntimeError("duplicate capability probe completion")
                    capabilities_observed = True
                    recorder.record(
                        event="engine_stage", stage="supervised_capabilities_completed"
                    )
                if line in {
                    "SESSION_INFO_STAGE opened",
                    "SESSION_INFO_STAGE cwd_and_session_matched",
                }:
                    recorder.record(
                        event="engine_stage",
                        stage=line.removeprefix("SESSION_INFO_STAGE "),
                    )
                if line in {
                    "SESSION_REUSE_STAGE first_opened",
                    "SESSION_REUSE_STAGE second_opened_same_process",
                    "SESSION_REUSE_STAGE both_cwds_and_sessions_matched",
                    "SESSION_REUSE_STAGE reuse_blocked_by_interaction",
                    "SESSION_REUSE_STAGE close_not_advertised",
                }:
                    recorder.record(
                        event="engine_stage",
                        stage=line.removeprefix("SESSION_REUSE_STAGE "),
                    )
                if line in {
                    "SESSION_REUSE_MODEL_STAGE first_completed",
                    "SESSION_REUSE_MODEL_STAGE second_opened_same_process",
                    "SESSION_REUSE_MODEL_STAGE both_markers_completed",
                }:
                    recorder.record(
                        event="engine_stage",
                        stage=line.removeprefix("SESSION_REUSE_MODEL_STAGE "),
                    )
                if line in {
                    "SYNTHETIC_TOOL_STAGE rejected_without_execution",
                    "SYNTHETIC_TOOL_STAGE allowed_once_in_temporary_workspace",
                    "SYNTHETIC_TOOL_STAGE next_session_rejected_without_execution",
                    "SYNTHETIC_TOOL_STAGE restarted_for_next_workspace",
                }:
                    recorder.record(
                        event="engine_stage",
                        stage=line.removeprefix("SYNTHETIC_TOOL_STAGE "),
                    )
                if mode == "synthetic_tool_replay":
                    match = re.fullmatch(
                        r"TOOL_REPLAY_OBSERVATION (\d{1,3}) (\d{1,3}) (\d{1,3}) (\d{1,3}) (true|false)",
                        line,
                    )
                    if match:
                        if replay_observed:
                            raise RuntimeError("duplicate replay observation")
                        replay_observed = True
                        recorder.record(
                            event="tool_replay_observation",
                            live_calls=int(match[1]),
                            live_updates=int(match[2]),
                            replay_calls=int(match[3]),
                            replay_updates=int(match[4]),
                            ids_match=match[5] == "true",
                        )
                    match = re.fullmatch(
                        r"TOOL_REPLAY_FIELD ([0-5]) (\d{1,3}) (\d{1,3}) (true|false)",
                        line,
                    )
                    if match:
                        index = int(match[1])
                        if index in replay_fields:
                            raise RuntimeError("duplicate replay field observation")
                        replay_fields.add(index)
                        recorder.record(
                            event="tool_replay_field",
                            field=(
                                "title",
                                "kind",
                                "status",
                                "rawInput",
                                "rawOutput",
                                "content",
                            )[index],
                            live_present=int(match[2]),
                            replay_present=int(match[3]),
                            equal=match[4] == "true",
                        )
                    if line == "TOOL_REPLAY_STAGE saved_history_not_duplicated":
                        replay_saved = True
                        recorder.record(
                            event="engine_stage", stage="saved_history_not_duplicated"
                        )
                    if line == "TOOL_REPLAY_STAGE sqlite_capture_retained_after_switch":
                        replay_sqlite = True
                        recorder.record(
                            event="engine_stage",
                            stage="sqlite_capture_retained_after_switch",
                        )
                    match = re.fullmatch(
                        r"TOOL_REPLAY_RESULT (matches|different|partial|unavailable|none) (\d{1,3}) (\d{1,3}) (true|false)",
                        line,
                    )
                    if match:
                        if replay_result:
                            raise RuntimeError("duplicate replay comparison result")
                        replay_result = True
                        labels = (
                            "title",
                            "name",
                            "kind",
                            "status",
                            "locations",
                            "content",
                            "rawInput",
                            "rawOutput",
                        )
                        different, missing = int(match[2]), int(match[3])
                        if different > 255 or missing > 255:
                            raise RuntimeError("invalid replay comparison fields")
                        recorder.record(
                            event="tool_replay_comparison",
                            status=match[1],
                            different_fields=[
                                label
                                for index, label in enumerate(labels)
                                if different & (1 << index)
                            ],
                            missing_fields=[
                                label
                                for index, label in enumerate(labels)
                                if missing & (1 << index)
                            ],
                            other_fields_uncompared=match[4] == "true",
                        )
                    match = re.fullmatch(
                        r"TOOL_REPLAY_ORDER (matches|different|partial|unavailable|none) (\d{1,4}) (\d{1,4}) (true|false)",
                        line,
                    )
                    if match:
                        if replay_order or int(match[2]) > 8704 or int(match[3]) > 8704:
                            raise RuntimeError("invalid replay order observation")
                        replay_order = True
                        recorder.record(
                            event="tool_replay_relative_order",
                            status=match[1],
                            local_items=int(match[2]),
                            agent_items=int(match[3]),
                            other_content_uncompared=match[4] == "true",
                        )
                    match = re.fullmatch(
                        r"TOOL_REPLAY_RAW_SHAPE (missing|null|bool|number|string|array|object) (\d{1,7}) (missing|null|bool|number|string|array|object) (\d{1,7})",
                        line,
                    )
                    if match:
                        recorder.record(
                            event="tool_replay_raw_shape",
                            live_type=match[1],
                            live_size=int(match[2]),
                            replay_type=match[3],
                            replay_size=int(match[4]),
                        )
                    match = re.fullmatch(
                        r"TOOL_REPLAY_RAW_KEYS (\d{1,4}) (\d{1,4}) (\d{1,4}) (\d{1,4})",
                        line,
                    )
                    if match:
                        shared, equal, live_only, replay_only = (
                            int(match[index]) for index in range(1, 5)
                        )
                        if equal > shared:
                            raise RuntimeError("invalid raw output key counts")
                        recorder.record(
                            event="tool_replay_raw_keys",
                            shared=shared,
                            equal=equal,
                            live_only=live_only,
                            replay_only=replay_only,
                        )
                    match = re.fullmatch(
                        r"TOOL_REPLAY_RAW_FIELD (\d{1,2}) (true|false) (true|false) (true|false)",
                        line,
                    )
                    if match:
                        labels = (
                            "output",
                            "stdout",
                            "stderr",
                            "exitCode",
                            "exit_code",
                            "code",
                            "shellId",
                            "status",
                            "duration",
                            "result",
                            "type",
                            "_meta",
                        )
                        index = int(match[1])
                        if index >= len(labels):
                            raise RuntimeError("invalid raw output field")
                        recorder.record(
                            event="tool_replay_raw_field",
                            field=labels[index],
                            live_present=match[2] == "true",
                            replay_present=match[3] == "true",
                            equal=match[4] == "true",
                        )
                if line == "EMPTY_LOAD_STAGE not_found_and_local_session_retained":
                    recorder.record(
                        event="engine_stage",
                        stage=line.removeprefix("EMPTY_LOAD_STAGE "),
                    )
                if line in {
                    "REUSED_TOOL_STAGE current_workspace_only",
                    "REUSED_TOOL_STAGE restarted_after_tool",
                }:
                    recorder.record(
                        event="engine_stage",
                        stage=line.removeprefix("REUSED_TOOL_STAGE "),
                    )
                if synthetic_image:
                    if line in {
                        "RESOURCE_REPLAY_STAGE session_opened",
                        "RESOURCE_REPLAY_STAGE file_created",
                        "RESOURCE_REPLAY_STAGE file_read",
                        "RESOURCE_REPLAY_STAGE submitted",
                    }:
                        recorder.record(
                            event="resource_replay_stage",
                            stage=line.removeprefix("RESOURCE_REPLAY_STAGE "),
                        )
                    if line in {
                        "RESOURCE_REPLAY_FILE_ERROR denied",
                        "RESOURCE_REPLAY_FILE_ERROR missing",
                        "RESOURCE_REPLAY_FILE_ERROR other",
                    }:
                        recorder.record(
                            event="resource_replay_file_error",
                            kind=line.removeprefix("RESOURCE_REPLAY_FILE_ERROR "),
                        )
                    match = re.fullmatch(
                        r"IMAGE_REPLAY_RESULT (matches|different|none|unavailable) (\d{1,3}) (\d{1,3})",
                        line,
                    )
                    if match:
                        if image_observed or int(match[2]) > 128 or int(match[3]) > 128:
                            raise RuntimeError("invalid image replay observation")
                        image_observed = True
                        recorder.record(
                            event="image_replay_comparison",
                            status=match[1],
                            local_blocks=int(match[2]),
                            agent_blocks=int(match[3]),
                        )
                    match = re.fullmatch(
                        r"IMAGE_CONTENT_ORDER_RESULT (matches|partial|different|none|unavailable) (\d{1,4}) (\d{1,4})",
                        line,
                    )
                    if match:
                        if (
                            image_content_order_observed
                            or int(match[2]) > 8320
                            or int(match[3]) > 8320
                        ):
                            raise RuntimeError(
                                "invalid image content-order observation"
                            )
                        image_content_order_observed = True
                        recorder.record(
                            event="image_content_order_comparison",
                            status=match[1],
                            local_items=int(match[2]),
                            agent_items=int(match[3]),
                        )
                    match = re.fullmatch(
                        r"RESOURCE_REPLAY_RESULT (matches|different|none|unavailable) (\d{1,3}) (\d{1,3})",
                        line,
                    )
                    if match:
                        if (
                            resource_observed
                            or int(match[2]) > 128
                            or int(match[3]) > 128
                        ):
                            raise RuntimeError("invalid resource-link observation")
                        resource_observed = True
                        recorder.record(
                            event="resource_replay_comparison",
                            status=match[1],
                            local_links=int(match[2]),
                            agent_links=int(match[3]),
                        )
                if benchmark:
                    drain = re.fullmatch(
                        r"SESSION_SWITCH_DRAIN ([0-9]{1,10}) ([0-9]{1,10})", line
                    )
                    if drain:
                        close_us, drain_us = (int(drain[index]) for index in (1, 2))
                        if max(close_us, drain_us) > 60_000_000:
                            raise RuntimeError("invalid event drain timing")
                        recorder.record(
                            event="event_drain_timing",
                            close_ms=round(close_us / 1000, 3),
                            drain_ms=round(drain_us / 1000, 3),
                        )
                    phase = re.fullmatch(
                        r"SESSION_SWITCH_PHASE (reuse|restart) (close_session|close_process|spawn|open) ([0-9]{1,10})",
                        line,
                    )
                    if phase:
                        case, stage, microseconds = (
                            phase.group(1),
                            phase.group(2),
                            int(phase.group(3)),
                        )
                        if microseconds > 60_000_000:
                            raise RuntimeError("invalid benchmark phase")
                        recorder.record(
                            event="switch_phase",
                            case=case,
                            stage=stage,
                            elapsed_ms=round(microseconds / 1000, 3),
                        )
                    match = re.fullmatch(
                        r"SESSION_SWITCH_BENCH (reuse|restart) ([0-9]{1,2}) ([0-9]{1,10})",
                        line,
                    )
                    if match:
                        case, index, microseconds = (
                            match.group(1),
                            int(match.group(2)),
                            int(match.group(3)),
                        )
                        if (
                            index in samples[case]
                            or not 0 <= index < 20
                            or microseconds > 60_000_000
                        ):
                            raise RuntimeError("invalid benchmark sample")
                        samples[case][index] = microseconds
                        recorder.record(
                            event="switch_measurement",
                            case=case,
                            index=index,
                            elapsed_ms=round(microseconds / 1000, 3),
                        )
            attempts = (
                gate.requests
                if use_model or synthetic_tool or synthetic_image
                else gate.model_attempts
            )
            if use_model:
                model_ok = (
                    attempts == 2
                    and not rejected
                    and gate.last_error_status is None
                    and len(observations) == 2
                    and all(
                        item["own_marker_in_request"]
                        and not item["other_marker_in_request"]
                        for item in observations
                    )
                )
            elif synthetic_tool:
                model_ok = synthetic_request_count_ok(mode, attempts)
                if mode == "synthetic_tool_replay":
                    model_ok = (
                        model_ok
                        and replay_observed
                        and len(replay_fields) == 6
                        and replay_result
                        and replay_order
                        and replay_saved
                        and replay_sqlite
                    )
            elif synthetic_image:
                recorder.record(
                    event="synthetic_image_input",
                    provider_received_image=image_requests == [True],
                )
                model_ok = (
                    synthetic_request_count_ok(mode, attempts)
                    and image_observed
                    and image_content_order_observed
                    and resource_observed
                    and image_requests == [True]
                )
            else:
                model_ok = attempts == 0 and (
                    mode != "capabilities" or capabilities_observed
                )
            if benchmark:
                model_ok = model_ok and all(
                    len(values) == 20 for values in samples.values()
                )
                if model_ok:
                    for case, values in samples.items():
                        ordered = sorted(values.values())
                        recorder.record(
                            event="switch_summary",
                            case=case,
                            samples=20,
                            p50_ms=round(statistics.median(ordered) / 1000, 3),
                            p95_ms=round(ordered[18] / 1000, 3),
                        )
            success = process.returncode == 0 and not timed_out and model_ok
            summary = {
                "event": "probe_end",
                "success": success,
                "timed_out": timed_out,
                "model_attempts": 0 if synthetic_tool or synthetic_image else attempts,
                "exit_status": process.returncode,
            }
            if synthetic_tool or synthetic_image:
                summary["synthetic_provider_requests"] = attempts
            recorder.record(**summary)
            return success


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--test-binary", type=Path, required=True)
    parser.add_argument(
        "--output", type=Path, required=True, help="new metadata-only JSONL file"
    )
    parser.add_argument(
        "--supervisor-binary",
        type=Path,
        help="use a local supervisor for synthetic tool tests or benchmarks",
    )
    cases = parser.add_mutually_exclusive_group()
    cases.add_argument(
        "--reuse",
        action="store_true",
        help="test two workspaces in one agent process without inference",
    )
    cases.add_argument(
        "--reuse-model",
        action="store_true",
        help="send at most two synthetic gpt-6-luna model requests",
    )
    cases.add_argument(
        "--synthetic-tool",
        action="store_true",
        help="test one fixed tool call with a local synthetic provider",
    )
    cases.add_argument(
        "--synthetic-tool-allow",
        action="store_true",
        help="allow one fixed tool call only inside the temporary sandbox",
    )
    cases.add_argument(
        "--synthetic-tool-reused",
        action="store_true",
        help="check a fixed tool call in a reused second workspace",
    )
    cases.add_argument(
        "--synthetic-tool-replay",
        action="store_true",
        help="compare fixed synthetic tool events before and after real CLI session load",
    )
    cases.add_argument(
        "--synthetic-image-replay",
        action="store_true",
        help="compare an image and resource link across real CLI session load using a local provider",
    )
    cases.add_argument(
        "--benchmark-switch",
        action="store_true",
        help="measure 20 switches each with reuse and restart, without inference",
    )
    cases.add_argument(
        "--benchmark-switch-reverse",
        action="store_true",
        help="measure the same cases in reverse order",
    )
    cases.add_argument(
        "--empty-load",
        action="store_true",
        help="check how a missing CLI session is presented and retained",
    )
    cases.add_argument(
        "--capabilities",
        action="store_true",
        help="run supervised CLI help and version probes without inference",
    )
    args = parser.parse_args()
    try:
        with open_private_log(args.output) as output:
            try:
                mode = (
                    "reuse_model"
                    if args.reuse_model
                    else "reuse"
                    if args.reuse
                    else "synthetic_tool"
                    if args.synthetic_tool
                    else "synthetic_tool_allow"
                    if args.synthetic_tool_allow
                    else "synthetic_tool_reused"
                    if args.synthetic_tool_reused
                    else "synthetic_tool_replay"
                    if args.synthetic_tool_replay
                    else "synthetic_image_replay"
                    if args.synthetic_image_replay
                    else "benchmark_switch"
                    if args.benchmark_switch
                    else "benchmark_switch_reverse"
                    if args.benchmark_switch_reverse
                    else "empty_load"
                    if args.empty_load
                    else "capabilities"
                    if args.capabilities
                    else "session_info"
                )
                success = run(
                    args.test_binary, output, mode, supervisor=args.supervisor_binary
                )
            except Exception as error:
                output.write(
                    json.dumps({"event": "probe_error", "type": type(error).__name__})
                    + "\n"
                )
                print(
                    "Probe stopped; only the error type was recorded.", file=sys.stderr
                )
                return 1
    except OSError:
        print("Cannot create new output file.", file=sys.stderr)
        return 1
    print("Probe finished; structural metadata only.")
    return 0 if success else 1


if __name__ == "__main__":
    raise SystemExit(main())
