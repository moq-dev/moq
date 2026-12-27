import moq


def test_url_helpers() -> None:
    assert moq.redact_url("https://user:pass@[::1]:8443/room?jwt=secret#frag") == ("https://[::1]:8443/room")
    assert moq.extract_jwt("https://relay/?jwt=&jwt=first&jwt=second") == "first"
    assert moq.extract_jwt("https://relay/?jwt=") is None
