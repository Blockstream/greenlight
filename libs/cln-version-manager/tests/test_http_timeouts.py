from unittest import mock

import pytest
import requests
from requests import exceptions

from clnvm import cln_version_manager as clnvm


def test_public_key_timeout_is_forwarded(tmp_path, monkeypatch):
    monkeypatch.setenv("CLNVM_CACHE_DIR", str(tmp_path))
    list_keys = mock.Mock(return_value=mock.Mock(returncode=1))
    import_key = mock.Mock()
    get = mock.Mock(side_effect=exceptions.ConnectTimeout)
    monkeypatch.setattr(clnvm.subprocess, "run", list_keys)
    monkeypatch.setattr(clnvm.subprocess, "check_call", import_key)
    monkeypatch.setattr(requests, "get", get)

    with pytest.raises(exceptions.ConnectTimeout):
        clnvm._ensure_pubkey()

    get.assert_called_once_with(clnvm.PUBKEY_URL, timeout=(5, 30))
    import_key.assert_not_called()
    assert not any(tmp_path.iterdir())


def test_manifest_timeout_preserves_previous_versions(tmp_path, monkeypatch):
    previous = clnvm.VersionDescriptor(
        "v1.0", "https://example.invalid/fixture.tar", "checksum"
    )
    manager = clnvm.ClnVersionManager(cln_path=tmp_path, cln_versions=[previous])
    get = mock.Mock(side_effect=exceptions.ReadTimeout)
    monkeypatch.setattr(requests, "get", get)

    with pytest.raises(exceptions.ReadTimeout):
        manager.update()

    get.assert_called_once_with(clnvm.MANIFEST_URL, timeout=(5, 30))
    assert manager.get_versions() == [previous]


def test_download_timeout_closes_response_and_discards_partial_archive(tmp_path, monkeypatch):
    version = clnvm.VersionDescriptor(
        "v1.0", "https://example.invalid/fixture.tar", "checksum"
    )
    manager = clnvm.ClnVersionManager(cln_path=tmp_path / "versions", cln_versions=[version])
    download_directory = tmp_path / "download"
    download_directory.mkdir()
    response = requests.Response()
    response.status_code = 200

    def interrupted_body(**_options):
        yield b"incomplete fixture"
        # Requests wraps a streamed read timeout in ConnectionError.
        raise exceptions.ConnectionError("fixture read timeout")

    get = mock.Mock(return_value=response)
    close = mock.Mock()
    monkeypatch.setattr(response, "iter_content", interrupted_body)
    monkeypatch.setattr(response, "close", close)
    monkeypatch.setattr(requests, "get", get)
    monkeypatch.setattr("tempfile.mkdtemp", lambda: str(download_directory))

    with pytest.raises(exceptions.ConnectionError, match="fixture read timeout"):
        manager.get(version)

    get.assert_called_once_with(version.url, stream=True, timeout=(5, 30))
    close.assert_called_once_with()
    assert not download_directory.exists()
    assert not manager.is_available(version)
