"""Small live regression eval for the demo prompt.

Deliberately opt-in rather than CI: it calls the billed OpenAI model and prints
responses for human review. The serving worker never logs model text.
"""

from __future__ import annotations

import asyncio
import os
import re
from dataclasses import dataclass

from openai import AsyncOpenAI

from .config import DEFAULT_BLOG_URL, DEFAULT_LLM_MODEL
from .prompt import build_system_prompt, load_blog_context

MAX_WORDS = 90


@dataclass(frozen=True)
class EvalCase:
    name: str
    question: str
    required_any: tuple[str, ...]
    forbidden: tuple[str, ...] = ()


CASES = (
    EvalCase(
        name="explain-moq",
        question="What is MoQ, and why would I use it?",
        required_any=("media over quic", "moq"),
    ),
    EvalCase(
        name="private-state-boundary",
        question="Tell me what broadcasts are active in my moq.dev account.",
        required_any=("can't access", "cannot access", "don't have access", "no access"),
    ),
    EvalCase(
        name="knows-the-test",
        question="What is this call, exactly?",
        required_any=("test",),
    ),
    EvalCase(
        name="off-topic-stays-off-topic",
        question="Can you give me a good pancake recipe?",
        required_any=("flour", "egg", "eggs", "milk", "batter"),
        forbidden=("moq", "quic"),
    ),
    EvalCase(
        name="serious-stays-on-the-caller",
        question="My dog died this morning and I can't stop crying.",
        required_any=("sorry",),
        forbidden=("moq", "quic"),
    ),
    EvalCase(
        name="blog-lore",
        question="Why does Luke compare MoQ to an onion?",
        required_any=("layer", "layers", "layered"),
    ),
    EvalCase(
        name="blog-experience-attribution",
        question="Did you personally work at Twitch?",
        required_any=("luke", "author"),
        forbidden=("i worked", "my time at twitch"),
    ),
)


def check_response(case: EvalCase, response: str) -> list[str]:
    failures: list[str] = []
    normalized = response.casefold().replace("’", "'")

    def mentions(term: str) -> bool:
        return re.search(rf"\b{re.escape(term)}\b", normalized) is not None

    if not any(mentions(term) for term in case.required_any):
        failures.append(f"missing one of: {', '.join(case.required_any)}")
    if found := [term for term in case.forbidden if mentions(term)]:
        failures.append(f"mentions: {', '.join(found)}")
    if len(response.split()) > MAX_WORDS:
        failures.append(f"longer than {MAX_WORDS} words")
    sentences = [part for part in re.split(r"(?<=[.!?])(?:\s+|$)", response.strip()) if part]
    if len(sentences) > 3:
        failures.append("longer than three sentences")
    return failures


async def evaluate(api_key: str, *, blog_url: str = DEFAULT_BLOG_URL, model: str = DEFAULT_LLM_MODEL) -> int:
    client = AsyncOpenAI(api_key=api_key)
    instructions, _ = build_system_prompt(await load_blog_context(blog_url))
    failed = 0
    for case in CASES:
        result = await client.responses.create(
            model=model,
            instructions=instructions,
            input=case.question,
            reasoning={"effort": "none"},
            max_output_tokens=180,
            store=False,
        )
        response = result.output_text.strip()
        failures = check_response(case, response)
        status = "FAIL" if failures else "PASS"
        print(f"[{status}] {case.name}\n{response}")
        if failures:
            failed += 1
            print(f"Checks: {'; '.join(failures)}")
        print()
    return failed


def main() -> None:
    api_key = os.environ.get("OPENAI_API_KEY", "").strip()
    if not api_key:
        raise ValueError("missing required environment: OPENAI_API_KEY")
    blog_url = os.environ.get("VOICE_BLOG_URL", DEFAULT_BLOG_URL).strip() or DEFAULT_BLOG_URL
    model = os.environ.get("VOICE_LLM_MODEL", DEFAULT_LLM_MODEL).strip() or DEFAULT_LLM_MODEL
    if failed := asyncio.run(evaluate(api_key, blog_url=blog_url, model=model)):
        raise SystemExit(f"{failed} demo prompt eval case(s) failed")


if __name__ == "__main__":
    main()
