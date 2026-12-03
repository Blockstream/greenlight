import pytest
from pyln.testing.utils import wait_for

from gltesting.fixtures import *  # noqa: F401,F403
from gltesting.peers import ENV_PEERS, PeerAddr, parse_peers

NODE_ID = "02" + "ab" * 32


def test_parse_peers():
    assert parse_peers(f"{NODE_ID}@cln:39735, ,{NODE_ID}@cln2:39736") == (
        PeerAddr(NODE_ID, "cln:39735"),
        PeerAddr(NODE_ID, "cln2:39736"),
    )
    assert parse_peers("") == ()


@pytest.mark.parametrize("value", [
    NODE_ID, f"{NODE_ID}@cln", f"{NODE_ID}@cln:port", "abc@cln:9735",
])
def test_parse_invalid(value):
    with pytest.raises(ValueError):
        PeerAddr.parse(value)


def test_node_connects_to_peers_from_env(request, monkeypatch, node_factory):
    """`GL_PEERS` alone gets a new node connected, with no explicit connect."""
    peer = node_factory.get_node()
    monkeypatch.setenv(ENV_PEERS, f"{peer.info['id']}@localhost:{peer.port}")
    # Only now: the scheduler fixture reads GL_PEERS when it is created.
    clients = request.getfixturevalue("clients")

    c = clients.new()
    c.register(configure=True)
    signer = c.signer().run_in_thread()
    c.node()

    wait_for(lambda: any(
        p["connected"] for p in peer.rpc.listpeers(c.node_id.hex())["peers"]
    ))
