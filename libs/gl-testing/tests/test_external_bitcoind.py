import base64
import json
import threading
from dataclasses import dataclass, field
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from typing import Any, Callable, Dict, Iterator, List

import pytest
from bitcoin.rpc import RawProxy  # type: ignore

from gltesting.external_bitcoind import ExternalBitcoinD

USER, PASSWORD = "user", "pass"


@dataclass
class FakeChain:
    """Mutable state behind the fake bitcoind."""

    chain: str = "signet"
    height: int = 200_000
    ibd: bool = False
    mempool: List[str] = field(default_factory=list)

    blocks_per_poll: int = 0

    confirm_on_next_block: List[str] = field(default_factory=list)
    calls: List[str] = field(default_factory=list)
    paths: List[str] = field(default_factory=list)

    def _mine(self, n: int) -> None:
        self.height += n
        self.mempool = [t for t in self.mempool if t not in self.confirm_on_next_block]

    def handle(self, method: str, params: List[Any]) -> Any:
        self.calls.append(method)
        if method == "getblockchaininfo":
            return {"chain": self.chain, "blocks": self.height,
                    "headers": self.height, "initialblockdownload": self.ibd}
        if method == "getblockcount":
            if self.blocks_per_poll:
                self._mine(self.blocks_per_poll)
            return self.height
        if method == "getblockhash":
            return f"{params[0]:064x}"
        if method == "getrawmempool":
            return list(self.mempool)
        if method == "getnewaddress":
            return "bcrt1qfakeaddress"
        if method == "generatetoaddress":
            start = self.height
            self._mine(params[0])
            return [f"{h:064x}" for h in range(start + 1, self.height + 1)]
        raise KeyError(method)


def _make_handler(state: FakeChain) -> Callable[..., BaseHTTPRequestHandler]:
    expected = "Basic " + base64.b64encode(f"{USER}:{PASSWORD}".encode()).decode()

    class Handler(BaseHTTPRequestHandler):
        def log_message(self, *args: Any) -> None:
            pass

        def do_POST(self) -> None:
            if self.headers.get("Authorization") != expected:
                self.send_response(401)
                self.end_headers()
                return
            state.paths.append(self.path)
            req = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
            try:
                body = {"result": state.handle(req["method"], req.get("params", [])),
                        "error": None, "id": req["id"]}
            except KeyError:
                body = {"result": None, "id": req["id"],
                        "error": {"code": -32601, "message": "Method not found"}}
            raw = json.dumps(body).encode()
            self.send_response(200)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(raw)))
            self.end_headers()
            self.wfile.write(raw)

    return Handler


@pytest.fixture
def fake_chain() -> Iterator[FakeChain]:
    yield FakeChain()


@pytest.fixture
def fake_bitcoind(fake_chain: FakeChain) -> Iterator[int]:
    """Serve `fake_chain` over HTTP and yield the port."""
    server = ThreadingHTTPServer(("127.0.0.1", 0), _make_handler(fake_chain))
    t = threading.Thread(target=server.serve_forever, daemon=True)
    t.start()
    yield server.server_address[1]
    server.shutdown()


def _ext(port: int, network: str = "signet", tmp_path=None, **kw: Any) -> ExternalBitcoinD:
    ext = ExternalBitcoinD(network=network, rpc_port=port, rpc_user=USER,
                           rpc_password=PASSWORD, bitcoin_dir=tmp_path, **kw)
    ext.poll_interval = 0.01
    return ext


def test_unknown_network_rejected() -> None:
    with pytest.raises(ValueError, match="Unsupported network"):
        ExternalBitcoinD(network="liquid")


@pytest.mark.parametrize("network,cln,port", [
    ("signet", "signet", 38332),
    ("testnet3", "testnet", 18332),
    ("testnet4", "testnet4", 48332),
    ("REGTEST", "regtest", 18443),
])
def test_network_defaults(network: str, cln: str, port: int) -> None:
    ext = ExternalBitcoinD(network=network)
    try:
        assert ext.network == cln
        assert ext.rpcport == port
        assert ext.lightning_opts()["network"] == cln
    finally:
        ext.stop()


def test_conf_file_is_flat_key_value(tmp_path) -> None:
    ext = ExternalBitcoinD(network="signet", rpc_host="10.0.0.5", rpc_port=1234,
                           rpc_user=USER, rpc_password=PASSWORD, bitcoin_dir=tmp_path)
    lines = (tmp_path / "bitcoin.conf").read_text().splitlines()
    assert lines == ["signet=1", "rpcconnect=10.0.0.5", "rpcport=1234",
                     f"rpcuser={USER}", f"rpcpassword={PASSWORD}"]
    assert ext.conf_file == str(tmp_path / "bitcoin.conf")


def test_tmpdir_is_removed_on_stop() -> None:
    ext = ExternalBitcoinD(network="signet")
    d = ext.bitcoin_dir
    assert (d / "bitcoin.conf").exists()
    ext.stop()
    assert not d.exists()


def test_start_accepts_matching_chain(fake_bitcoind: int, tmp_path) -> None:
    _ext(fake_bitcoind, tmp_path=tmp_path).start(wait_timeout=2)


def test_start_rejects_wrong_chain(fake_bitcoind: int, fake_chain: FakeChain, tmp_path) -> None:
    fake_chain.chain = "test"
    with pytest.raises(RuntimeError, match="Network mismatch"):
        _ext(fake_bitcoind, tmp_path=tmp_path).start(wait_timeout=2)


def test_start_rejects_ibd(fake_bitcoind: int, fake_chain: FakeChain, tmp_path) -> None:
    fake_chain.ibd = True
    with pytest.raises(RuntimeError, match="initial block download"):
        _ext(fake_bitcoind, tmp_path=tmp_path).start(wait_timeout=2)


def test_start_tolerates_ibd_when_it_can_mine(fake_bitcoind: int, fake_chain: FakeChain, tmp_path) -> None:
    fake_chain.chain, fake_chain.ibd = "regtest", True
    _ext(fake_bitcoind, network="regtest", tmp_path=tmp_path).start(wait_timeout=2)


def test_start_unreachable(tmp_path) -> None:
    from ephemeral_port_reserve import reserve
    with pytest.raises(RuntimeError, match="Could not reach"):
        _ext(reserve(), tmp_path=tmp_path).start(wait_timeout=1)


def test_wallet_path_is_used(fake_bitcoind: int, fake_chain: FakeChain, tmp_path) -> None:
    _ext(fake_bitcoind, tmp_path=tmp_path, wallet="lsp").rpc.getblockcount()
    assert fake_chain.paths[-1] == "/wallet/lsp"


def test_generate_block_mines_on_regtest(fake_bitcoind: int, fake_chain: FakeChain, tmp_path) -> None:
    fake_chain.chain = "regtest"
    ext = _ext(fake_bitcoind, network="regtest", tmp_path=tmp_path)
    hashes = ext.generate_block(3)
    assert len(hashes) == 3
    assert fake_chain.height == 200_003
    assert "generatetoaddress" in fake_chain.calls


def test_generate_block_waits_on_signet(fake_bitcoind: int, fake_chain: FakeChain, tmp_path) -> None:
    fake_chain.blocks_per_poll = 1  # the first poll (the baseline) also mines one
    hashes = _ext(fake_bitcoind, tmp_path=tmp_path).generate_block(2)
    assert hashes == [f"{h:064x}" for h in (200_002, 200_003)]
    assert "generatetoaddress" not in fake_chain.calls


def test_generate_block_waits_for_tx_confirmation(fake_bitcoind: int, fake_chain: FakeChain, tmp_path) -> None:
    fake_chain.mempool = ["aa" * 32]
    fake_chain.confirm_on_next_block = ["aa" * 32]
    fake_chain.blocks_per_poll = 1
    _ext(fake_bitcoind, tmp_path=tmp_path).generate_block(1, wait_for_mempool="aa" * 32)
    assert fake_chain.mempool == []


def test_generate_block_times_out(fake_bitcoind: int, tmp_path) -> None:
    ext = _ext(fake_bitcoind, tmp_path=tmp_path, block_timeout=0)
    with pytest.raises(TimeoutError):
        ext.generate_block(1)


def test_can_mine_override_for_custom_signet(fake_bitcoind: int, fake_chain: FakeChain, tmp_path) -> None:
    _ext(fake_bitcoind, tmp_path=tmp_path, can_mine=True).generate_block(1)
    assert "generatetoaddress" in fake_chain.calls


def test_proxy_forwards_through_conf_file(fake_bitcoind: int, fake_chain: FakeChain, tmp_path) -> None:
    """lightningd talks to the proxy; the proxy must reach the remote node."""
    ext = _ext(fake_bitcoind, tmp_path=tmp_path)
    proxy = ext.get_proxy()
    try:
        # The proxy does not check credentials, like it does for lightningd.
        client = RawProxy(service_url=f"http://x:y@127.0.0.1:{proxy.rpcport}")
        assert client._call("getblockcount") == fake_chain.height
    finally:
        ext.stop()
    assert ext.proxies == []


def test_from_env(monkeypatch: pytest.MonkeyPatch, tmp_path) -> None:
    monkeypatch.setenv("TEST_NETWORK", "signet")
    monkeypatch.delenv("BITCOIND_NETWORK", raising=False)
    monkeypatch.setenv("BITCOIND_RPC_HOST", "bitcoind.local")
    monkeypatch.setenv("BITCOIND_RPC_PORT", "4242")
    monkeypatch.setenv("BITCOIND_WALLET", "lsp")
    monkeypatch.setenv("BITCOIND_CAN_MINE", "1")
    ext = ExternalBitcoinD.from_env(bitcoin_dir=tmp_path)
    assert (ext.network, ext.rpc_host, ext.rpcport, ext.wallet, ext.can_mine) == (
        "signet", "bitcoind.local", 4242, "lsp", True)
    assert ext.service_url.endswith("@bitcoind.local:4242/wallet/lsp")
