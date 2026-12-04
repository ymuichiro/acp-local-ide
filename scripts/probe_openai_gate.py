"""Temporary probe-only gateway that forwards only the selected OpenAI model."""

import hmac
import json
import secrets
import threading
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from urllib.error import HTTPError, URLError
from urllib.request import Request, urlopen

MAX_BODY = 8 * 1024 * 1024
MAX_OUTPUT = 1024
MAX_MODEL_REQUESTS: int = 8


def prepare_body(body, endpoint, model, max_output=MAX_OUTPUT):
    value = json.loads(body)
    if not isinstance(value, dict) or value.get("model") != model:
        raise ValueError("model mismatch")
    limit = "max_output_tokens" if endpoint == "/v1/responses" else "max_tokens"
    current = value.get(limit)
    if current is None:
        value[limit] = max_output
    elif not isinstance(current, int) or isinstance(current, bool) or current < 1:
        raise ValueError("invalid output limit")
    else:
        value[limit] = min(current, max_output)
    return json.dumps(value, ensure_ascii=False, separators=(",", ":")).encode("utf-8")


class ModelGate:
    def __init__(
        self,
        model,
        api_key,
        record,
        *,
        max_requests=None,
        max_output=MAX_OUTPUT,
        observe_request=None,
        isolate_client_key=False,
    ):
        if max_requests is None:
            max_requests = MAX_MODEL_REQUESTS
        if (
            not isinstance(max_requests, int)
            or isinstance(max_requests, bool)
            or not 1 <= max_requests <= MAX_MODEL_REQUESTS
            or not isinstance(max_output, int)
            or isinstance(max_output, bool)
            or not 1 <= max_output <= MAX_OUTPUT
            or not isinstance(isolate_client_key, bool)
        ):
            raise ValueError("invalid model probe limits")
        self.model = model
        self.api_key = api_key
        # A probe can use a separate random key for the local gateway so its
        # sandboxed CLI never receives the real upstream credential.
        self.client_key = secrets.token_urlsafe(32) if isolate_client_key else api_key
        self.record = record
        self.max_requests = max_requests
        self.max_output = max_output
        # Optional probe-specific analysis is in memory only; callers must not
        # record the body, credentials, session identities or response text.
        self.observe_request = observe_request
        self.secret_path = secrets.token_urlsafe(24)
        self.requests = 0
        self.last_error_status = None
        self.lock = threading.Lock()
        gate = self

        class QuietServer(ThreadingHTTPServer):
            def handle_error(self, request: object, client_address: object) -> None:
                # Never print request data or exception details from this proxy.
                del request, client_address

        class Handler(BaseHTTPRequestHandler):
            protocol_version = "HTTP/1.0"

            def log_message(self, format: str, *args: object) -> None:
                del format, args

            def error_response(self, status):
                body = b'{"error":{"message":"probe request rejected"}}'
                self.send_response(status)
                self.send_header("Content-Type", "application/json")
                self.send_header("Content-Length", str(len(body)))
                self.end_headers()
                self.wfile.write(body)

            def do_GET(self):
                self.handle_request("GET")

            def do_POST(self):
                self.handle_request("POST")

            def handle_request(self, method):
                self.connection.settimeout(30)
                prefix = f"/{gate.secret_path}"
                endpoint = (
                    self.path.removeprefix(prefix)
                    if self.path.startswith(prefix + "/")
                    else ""
                )
                permitted = (
                    method == "POST"
                    and endpoint in {"/v1/responses", "/v1/chat/completions"}
                ) or (
                    method == "GET"
                    and endpoint in {"/v1/models", f"/v1/models/{gate.model}"}
                )
                auth = self.headers.get("Authorization", "")
                expected = f"Bearer {gate.client_key}"
                if not permitted or not hmac.compare_digest(auth, expected):
                    self.error_response(403)
                    return
                body = None
                if method == "POST":
                    try:
                        length = int(self.headers.get("Content-Length", "-1"))
                        if (
                            length < 0
                            or length > MAX_BODY
                            or self.headers.get("Transfer-Encoding")
                        ):
                            raise ValueError("invalid length")
                        body = self.rfile.read(length)
                        if len(body) != length:
                            raise ValueError("short body")
                        body = prepare_body(body, endpoint, gate.model, gate.max_output)
                    except (ValueError, UnicodeError, json.JSONDecodeError):
                        gate.record(
                            event="openai_model_request_rejected",
                            reason="invalid_or_different_model",
                        )
                        self.error_response(400)
                        return
                    with gate.lock:
                        if gate.requests >= gate.max_requests:
                            gate.record(
                                event="openai_model_request_rejected",
                                reason="request_limit",
                            )
                            self.error_response(429)
                            return
                        gate.requests += 1
                        number = gate.requests
                    if gate.observe_request is not None:
                        try:
                            gate.observe_request(body, number)
                        except Exception:
                            gate.record(
                                event="openai_model_request_rejected",
                                reason="observer_failed",
                            )
                            self.error_response(400)
                            return
                    gate.record(
                        event="openai_model_request",
                        requested_model=gate.model,
                        ordinal=number,
                        output_tokens_cap=gate.max_output,
                    )
                headers = {
                    "Authorization": f"Bearer {gate.api_key}",
                    "Accept-Encoding": "identity",
                }
                for key in (
                    "Content-Type",
                    "Accept",
                    "OpenAI-Organization",
                    "OpenAI-Project",
                    "OpenAI-Beta",
                ):
                    if self.headers.get(key):
                        headers[key] = self.headers[key]
                request = Request(
                    "https://api.openai.com" + endpoint,
                    data=body,
                    headers=headers,
                    method=method,
                )
                try:
                    try:
                        response = urlopen(request, timeout=30)
                    except HTTPError as error:
                        response = error
                    with response:
                        status = response.status
                        if not isinstance(status, int):
                            raise ValueError("upstream response has no HTTP status")
                        gate.record(
                            event="openai_response",
                            status=status,
                            model_request=method == "POST",
                        )
                        if method == "POST" and status >= 400:
                            with gate.lock:
                                gate.last_error_status = status
                        self.send_response(status)
                        self.send_header(
                            "Content-Type",
                            response.headers.get("Content-Type", "application/json"),
                        )
                        self.send_header("Cache-Control", "no-store")
                        self.end_headers()
                        while True:
                            data = getattr(response, "read1", response.read)(65536)
                            if not data:
                                break
                            self.wfile.write(data)
                            self.wfile.flush()
                except (OSError, URLError):
                    gate.record(event="openai_connection_unavailable")

        self.server = QuietServer(("127.0.0.1", 0), Handler)
        self.thread = threading.Thread(target=self.server.serve_forever, daemon=True)

    @property
    def base_url(self):
        return f"http://127.0.0.1:{self.server.server_port}/{self.secret_path}/v1"

    def __enter__(self):
        self.thread.start()
        return self

    def __exit__(self, *_args):
        self.server.shutdown()
        self.server.server_close()
        self.thread.join()
