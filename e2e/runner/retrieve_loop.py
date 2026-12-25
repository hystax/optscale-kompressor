"""The retrieve loop, buffered and streamed, for every API family."""

import itertools

from .http import PROXY, post, recorded, reset_provider
from .checks import check, log_payload


def retrieve_loop(
    family: str, path: str, body: dict, streamed: bool, narrate: bool = False
) -> None:
    """The proxy answers its own tool call and hides the round from the client."""
    reset_provider()
    label = f"{family}{' streamed' if streamed else ''}{' narrated' if narrate else ''}"
    extra = {"x-kompressor-mode": "recoverable"}
    if narrate:
        extra["x-e2e-narrate"] = "1"
    status, headers, response = post(f"{PROXY}{path}", body, extra)
    check(status == 200, f"[{label}] the client gets one answer", f"status {status}")

    text = response.decode("utf-8", "replace")
    check(
        "optscale_kompressor_retrieve" not in text,
        f"[{label}] and never sees the tool it did not declare",
    )

    seen = recorded()
    check(
        len(seen) >= 2,
        f"[{label}] the proxy went back to the provider with the fragment",
        f"{len(seen)} upstream request(s); the loop did not run",
    )
    if len(seen) >= 2:
        check(
            any(
                marker in seen[1]["body"]
                for marker in ('"role":"tool"', '"function_call_output"', '"tool_result"')
            ),
            f"[{label}] the second round carries the retrieved fragment",
        )
    if not streamed:
        rounds = headers.get("x-kompressor-retrieve-rounds")
        check(rounds not in (None, "0"), f"[{label}] the round is reported in a header", f"got {rounds!r}")


def retrieve_loops() -> None:
    print("\nretrieve loop")
    # One payload per scenario. A shared one makes every scenario the same
    # conversation, and the second retrieval of the same handle then promotes
    # it out of being elided at all. See `log_payload`.
    tags = iter(f"r{n}" for n in itertools.count(1))
    scenario = lambda: log_payload(tag=next(tags))  # noqa: E731
    retrieve_loop(
        "openai_chat",
        "/v1/chat/completions",
        {"model": "gpt-4", "messages": [{"role": "user", "content": scenario()}]},
        streamed=False,
    )
    retrieve_loop(
        "anthropic",
        "/v1/messages",
        {
            "model": "claude-x",
            "max_tokens": 64,
            "messages": [{"role": "user", "content": scenario()}],
        },
        streamed=False,
    )
    retrieve_loop(
        "openai_responses",
        "/v1/responses",
        {"model": "gpt-4", "input": [{"role": "user", "content": [{"type": "input_text", "text": scenario()}]}]},
        streamed=False,
    )
    retrieve_loop(
        "openai_chat",
        "/v1/chat/completions",
        {"model": "gpt-4", "stream": True, "messages": [{"role": "user", "content": scenario()}]},
        streamed=True,
    )
    retrieve_loop(
        "anthropic",
        "/v1/messages",
        {
            "model": "claude-x",
            "max_tokens": 64,
            "stream": True,
            "messages": [{"role": "user", "content": scenario()}],
        },
        streamed=True,
    )
    # The second case that shipped broken, and the more expensive one. A
    # reasoning model says a sentence before it calls a tool; the relay used to
    # read that sentence as proof the turn belonged to the client, hand the
    # buffer over and relay everything after it untouched — so the retrieve
    # calls reached a client that answered `unsupported call` and the fragment
    # was lost. Measured against codex on gpt-5.5: thirteen calls leaked in one
    # session, nothing fetched, and the bug hunt read FAIL. The same commit on
    # gpt-6-sol, which calls without narrating, retrieved twenty and passed —
    # which is how a defect this total hid behind a green suite.
    retrieve_loop(
        "openai_responses",
        "/v1/responses",
        {
            "model": "gpt-4",
            "stream": True,
            "input": [{"role": "user", "content": [{"type": "input_text", "text": scenario()}]}],
        },
        streamed=True,
        narrate=True,
    )
    # The case that shipped broken. The provider answers this one with **no
    # Content-Type at all**, which is what chatgpt.com does: the proxy used to
    # require the header to recognise a stream, so the whole response took the
    # buffered path, the relay never ran, and the model's `optscale_kompressor_retrieve`
    # call reached the client — which rejected it and answered without the
    # fragment. Measured against real codex before the fix: a wrong answer.
    retrieve_loop(
        "openai_responses",
        "/v1/responses",
        {
            "model": "gpt-4",
            "stream": True,
            "input": [{"role": "user", "content": [{"type": "input_text", "text": scenario()}]}],
        },
        streamed=True,
    )


def a_stream_the_provider_does_not_label_is_still_relayed() -> None:
    """The provider sends the Responses stream with no Content-Type.

    `retrieve_loops` covers what that costs when a retrieve call is in flight.
    This covers the plainer half: a streamed answer with nothing to retrieve
    still has to reach the client, and reach it as a stream rather than as one
    buffered lump delivered when the model has finished.
    """
    print("\nan unlabelled stream")
    reset_provider()
    body = {
        "model": "gpt-4",
        "stream": True,
        "input": [{"role": "user", "content": [{"type": "input_text", "text": "hello"}]}],
    }
    status, _, raw = post(f"{PROXY}/v1/responses", body)
    text = raw.decode("utf-8", "replace") if isinstance(raw, bytes) else str(raw)
    check(status == 200, "an unlabelled stream is relayed", f"status {status}")
    check(
        "response.completed" in text,
        "and the client receives the frames",
        "the body carried no Responses events",
    )
    check("optscale_kompressor_retrieve" not in text, "and never sees our tool")
