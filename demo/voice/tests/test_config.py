"""Unit tests for configuration validation and URL redaction."""

from __future__ import annotations

import pytest

from moq_voice_demo.config import (
    DEFAULT_BLOG_URL,
    DEFAULT_CARTESIA_VOICE_ID,
    DEFAULT_RELAY_URL,
    Config,
    redact_url,
)


def _live_env(**extra: str) -> dict[str, str]:
    base = {
        "MOQ_URL": "https://cdn.moq.pro/demo?jwt=secret-token",
        "DEEPGRAM_API_KEY": "dg-key",
        "OPENAI_API_KEY": "oa-key",
        "CARTESIA_API_KEY": "ct-key",
    }
    base.update(extra)
    return base


def test_live_config_loads_defaults():
    cfg = Config.from_environ(_live_env())
    assert cfg.relay_url == "https://cdn.moq.pro/demo?jwt=secret-token"
    assert cfg.request_prefix == "viewer/voice"
    assert cfg.response_prefix == "voice"
    assert cfg.status_path == "voice/status"
    assert cfg.blog_url == DEFAULT_BLOG_URL
    assert not cfg.fake
    assert cfg.providers is not None
    assert cfg.providers.cartesia_voice_id == DEFAULT_CARTESIA_VOICE_ID
    assert "dg-key" not in repr(cfg.providers)
    assert "oa-key" not in repr(cfg.providers)
    assert "ct-key" not in repr(cfg.providers)


def test_fake_mode_requires_no_provider_keys():
    cfg = Config.from_environ({}, fake=True)
    assert cfg.fake
    assert cfg.relay_url == DEFAULT_RELAY_URL
    assert cfg.providers is None


def test_missing_provider_keys_fail_loud():
    with pytest.raises(ValueError, match="CARTESIA_API_KEY"):
        Config.from_environ({"DEEPGRAM_API_KEY": "a", "OPENAI_API_KEY": "b"})


def test_blog_url_can_be_disabled():
    cfg = Config.from_environ(_live_env(VOICE_BLOG_URL="none"))
    assert cfg.blog_url is None


def test_equal_prefixes_refused():
    with pytest.raises(ValueError, match="must differ"):
        Config.from_environ(_live_env(VOICE_REQUEST_PREFIX="voice", VOICE_RESPONSE_PREFIX="voice"))


@pytest.mark.parametrize("bad_url", ["ftp://example.com", "not-a-url", "https://"])
def test_invalid_relay_url_refused(bad_url: str):
    with pytest.raises(ValueError, match="MOQ_URL"):
        Config.from_environ({"MOQ_URL": bad_url}, fake=True)


def test_redact_url_strips_jwt_and_fragment():
    assert redact_url("https://cdn.moq.pro/demo?jwt=supersecret#frag") == "https://cdn.moq.pro/demo"
