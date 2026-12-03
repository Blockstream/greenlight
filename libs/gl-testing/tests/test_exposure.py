import pytest
from gltesting.exposure import (
    ENV_ADVERTISE_HOST, ENV_BIND_HOST, ENV_SCHEDULER_PORT, Exposure,
)


@pytest.fixture
def clean_env(monkeypatch):
    for var in (ENV_ADVERTISE_HOST, ENV_BIND_HOST, ENV_SCHEDULER_PORT):
        monkeypatch.delenv(var, raising=False)
    return monkeypatch


def test_defaults_stay_local(clean_env):
    e = Exposure.from_env()
    assert e == Exposure()
    assert e.uri(1234) == "https://localhost:1234"
    assert e.cert_hosts == ["localhost"]
    assert e.probe_host == "127.0.0.1"


def test_env_exposes_server(clean_env):
    clean_env.setenv(ENV_ADVERTISE_HOST, "192.168.1.10")
    clean_env.setenv(ENV_BIND_HOST, "0.0.0.0")
    clean_env.setenv(ENV_SCHEDULER_PORT, "2601")
    e = Exposure.from_env()
    assert e.uri(2601) == "https://192.168.1.10:2601"
    assert e.cert_hosts == ["localhost", "192.168.1.10"]
    assert e.probe_host == "localhost"
    assert e.scheduler_port == 2601
