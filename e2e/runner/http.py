"""Requests to the proxy and its API, and what the mock provider recorded."""

import json
import os
import time
import urllib.error
import urllib.request

API = os.environ.get("KOMPRESSOR_API", "http://kompressor:8817")

PROXY = os.environ.get("KOMPRESSOR_PROXY", "http://kompressor:8817")

PROVIDER = os.environ.get("PROVIDER", "http://provider:8080")


def post(url: str, payload, headers: dict | None = None, raw: bytes | None = None):
    body = raw if raw is not None else json.dumps(payload).encode()
    request = urllib.request.Request(url, data=body, method="POST")
    request.add_header("content-type", "application/json")
    for key, value in (headers or {}).items():
        request.add_header(key, value)
    try:
        with urllib.request.urlopen(request, timeout=120) as response:
            return response.status, dict(response.headers), response.read()
    except urllib.error.HTTPError as error:
        return error.code, dict(error.headers), error.read()


def get(url: str):
    with urllib.request.urlopen(url, timeout=60) as response:
        return response.status, response.read()


def wait_for(url: str, seconds: int = 120) -> None:
    deadline = time.time() + seconds
    last = ""
    while time.time() < deadline:
        try:
            status, _ = get(url)
            if status == 200:
                return
        except Exception as error:  # noqa: BLE001 - any failure means not ready
            last = repr(error)
        time.sleep(0.5)
    raise SystemExit(f"{url} never became ready: {last}")


def recorded() -> list[dict]:
    _, body = get(f"{PROVIDER}/_recorded")
    return json.loads(body)


def reset_provider() -> None:
    post(f"{PROVIDER}/_reset", {})
