"""Configuration for the self-hosted Voice AI demo worker."""

from __future__ import annotations

import os
from collections.abc import Mapping
from dataclasses import dataclass
from urllib.parse import urlsplit, urlunsplit

DEFAULT_RELAY_URL = "http://localhost:4443"
DEFAULT_REQUEST_PREFIX = "viewer/voice"
DEFAULT_RESPONSE_PREFIX = "voice"
DEFAULT_CARTESIA_VOICE_ID = "79a125e8-cd45-4c13-8a67-188112f4dd22"
DEFAULT_LLM_MODEL = "gpt-5.6-luna"
DEFAULT_BLOG_URL = "https://moq.dev/blog.json"
DEFAULT_MAX_SESSIONS = 3
DEFAULT_MAX_DURATION_SECS = 300
DEFAULT_DAILY_BUDGET_SECS = 600 * 60


@dataclass(frozen=True)
class ProviderKeys:
    """Provider API keys for live STT, LLM, and TTS legs."""

    deepgram_api_key: str
    openai_api_key: str
    cartesia_api_key: str
    cartesia_voice_id: str = DEFAULT_CARTESIA_VOICE_ID
    llm_model: str = DEFAULT_LLM_MODEL

    def __repr__(self) -> str:
        return (
            f"ProviderKeys(cartesia_voice_id={self.cartesia_voice_id!r}, llm_model={self.llm_model!r}, keys=<redacted>)"
        )


@dataclass(frozen=True)
class Config:
    """Validated runtime settings for the voice worker."""

    relay_url: str
    request_prefix: str
    response_prefix: str
    max_sessions: int
    max_duration_secs: int
    daily_budget_secs: int
    blog_url: str | None
    providers: ProviderKeys | None
    log_level: str = "INFO"

    @property
    def fake(self) -> bool:
        return self.providers is None

    @property
    def status_path(self) -> str:
        return f"{self.response_prefix}/status"

    @classmethod
    def from_environ(
        cls,
        environ: Mapping[str, str] = os.environ,
        *,
        relay_url: str | None = None,
        fake: bool = False,
        log_level: str | None = None,
    ) -> Config:
        """Load and validate configuration from environment variables and CLI overrides."""
        raw_url = (relay_url if relay_url is not None else environ.get("MOQ_URL", DEFAULT_RELAY_URL)).strip()
        _validate_relay_url(raw_url)

        request_prefix = _clean_prefix(
            environ.get("VOICE_REQUEST_PREFIX", DEFAULT_REQUEST_PREFIX),
            "VOICE_REQUEST_PREFIX",
        )
        response_prefix = _clean_prefix(
            environ.get("VOICE_RESPONSE_PREFIX", DEFAULT_RESPONSE_PREFIX),
            "VOICE_RESPONSE_PREFIX",
        )
        if request_prefix == response_prefix:
            raise ValueError("VOICE_REQUEST_PREFIX and VOICE_RESPONSE_PREFIX must differ")

        max_sessions = _parse_positive_int(environ, "VOICE_MAX_SESSIONS", DEFAULT_MAX_SESSIONS)
        max_duration_secs = _parse_positive_int(environ, "VOICE_MAX_DURATION_SECS", DEFAULT_MAX_DURATION_SECS)
        daily_budget_secs = _parse_positive_int(environ, "VOICE_DAILY_BUDGET_SECS", DEFAULT_DAILY_BUDGET_SECS)

        raw_blog = environ.get("VOICE_BLOG_URL", DEFAULT_BLOG_URL).strip()
        blog_url: str | None = None
        if raw_blog and raw_blog.lower() != "none":
            _validate_http_url(raw_blog, "VOICE_BLOG_URL")
            blog_url = raw_blog

        providers: ProviderKeys | None = None
        if not fake:
            missing = [
                name
                for name in ("DEEPGRAM_API_KEY", "OPENAI_API_KEY", "CARTESIA_API_KEY")
                if not environ.get(name, "").strip()
            ]
            if missing:
                raise ValueError(
                    f"missing required environment: {', '.join(missing)} (or pass --fake for offline mode)"
                )
            providers = ProviderKeys(
                deepgram_api_key=environ["DEEPGRAM_API_KEY"].strip(),
                openai_api_key=environ["OPENAI_API_KEY"].strip(),
                cartesia_api_key=environ["CARTESIA_API_KEY"].strip(),
                cartesia_voice_id=environ.get("CARTESIA_VOICE_ID", "").strip() or DEFAULT_CARTESIA_VOICE_ID,
                llm_model=environ.get("VOICE_LLM_MODEL", "").strip() or DEFAULT_LLM_MODEL,
            )

        level = (log_level or environ.get("VOICE_LOG_LEVEL", "INFO")).strip().upper() or "INFO"
        return cls(
            relay_url=raw_url,
            request_prefix=request_prefix,
            response_prefix=response_prefix,
            max_sessions=max_sessions,
            max_duration_secs=max_duration_secs,
            daily_budget_secs=daily_budget_secs,
            blog_url=blog_url,
            providers=providers,
            log_level=level,
        )


def redact_url(url: str) -> str:
    """Strip query parameters and fragments so relay JWTs never reach logs."""
    parts = urlsplit(url)
    return urlunsplit((parts.scheme, parts.netloc, parts.path, "", ""))


def _validate_relay_url(url: str) -> None:
    parts = urlsplit(url)
    if parts.scheme not in ("http", "https") or not parts.netloc:
        raise ValueError("MOQ_URL must be an http:// or https:// URL")


def _validate_http_url(url: str, name: str) -> None:
    parts = urlsplit(url)
    if parts.scheme not in ("http", "https") or not parts.netloc:
        raise ValueError(f"{name} must be an http:// or https:// URL")


def _clean_prefix(raw: str, name: str) -> str:
    prefix = raw.strip().strip("/")
    if not prefix or any(seg in ("", ".", "..") for seg in prefix.split("/")):
        raise ValueError(f"{name} must be a non-empty broadcast path prefix")
    return prefix


def _parse_positive_int(environ: Mapping[str, str], name: str, default: int) -> int:
    raw = environ.get(name, "").strip()
    if not raw:
        return default
    try:
        value = int(raw)
    except ValueError as err:
        raise ValueError(f"{name} must be a positive integer") from err
    if value < 1:
        raise ValueError(f"{name} must be a positive integer")
    return value
