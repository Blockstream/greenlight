import pytest
from pyln.testing.utils import TEST_NETWORK, wait_for

from gltesting.external_bitcoind import external_bitcoind_enabled
from gltesting.fixtures import *  # noqa: F401,F403

pytestmark = pytest.mark.skipif(
    not external_bitcoind_enabled(),
    reason="set BITCOIND_EXTERNAL=1 to run against an external bitcoind",
)


def _gl_node(clients):
    c = clients.new()
    c.register(configure=True)
    signer = c.signer().run_in_thread()
    return c.node(), signer


def test_ext_network(bitcoind):
    assert bitcoind.network == TEST_NETWORK
    assert bitcoind.rpc.getblockchaininfo()["chain"] == bitcoind.spec.rpc_chain


def test_ext_gl_sync(clients, bitcoind):
    """The GL node starts on the external network and syncs to its tip."""
    gl, _signer = _gl_node(clients)

    info = gl.get_info()
    assert info.network == bitcoind.network

    wait_for(lambda: gl.get_info().blockheight >= bitcoind.rpc.getblockcount() - 1)


def test_ext_lsp_node(node_factory, bitcoind):
    """pyln nodes (e.g. the LSP) also run on the external network."""
    (lsp,) = node_factory.get_nodes(1)
    assert lsp.rpc.getinfo()["network"] == bitcoind.network


def test_ext_lsp_invoice(clients, bitcoind, lsps_server):
    """A GL node linked to an LSP gets a JIT invoice routed via the LSP."""
    gl, _signer = _gl_node(clients)
    lsp_id = lsps_server.info["id"]
    gl.connect_peer(lsp_id, f"localhost:{lsps_server.port}")

    res = gl.lsp_invoice(label="ext-lsp", description="external", amount_msat=31337)

    decoded = lsps_server.rpc.decode(res.bolt11)
    assert decoded["currency"] == {
        "bitcoin": "bc", "testnet": "tb", "testnet4": "tb",
        "signet": "tbs", "regtest": "bcrt",
    }[bitcoind.network]
    routes = decoded.get("routes", decoded.get("route_hints", []))
    assert len(routes) == 1
    hop = routes[0][0] if isinstance(routes[0], list) else routes[0]
    assert hop.get("pubkey", hop.get("node_id")) == lsp_id
    assert res.opening_fee_msat == 1000
