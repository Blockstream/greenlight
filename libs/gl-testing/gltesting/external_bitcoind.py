import logging
import os
import tempfile
import time
from dataclasses import dataclass
from pathlib import Path
from typing import Any, Dict, List, Optional, Union

from bitcoin.rpc import JSONRPCError, RawProxy
from pyln.testing.btcproxy import BitcoinRpcProxy

logger = logging.getLogger(__name__)

ENV_ENABLE = "BITCOIND_EXTERNAL"
ENV_NETWORK = "BITCOIND_NETWORK"
ENV_HOST = "BITCOIND_RPC_HOST"
ENV_PORT = "BITCOIND_RPC_PORT"
ENV_USER = "BITCOIND_RPC_USER"
ENV_PASSWORD = "BITCOIND_RPC_PASSWORD"
ENV_WALLET = "BITCOIND_WALLET"
ENV_CAN_MINE = "BITCOIND_CAN_MINE"
ENV_BLOCK_TIMEOUT = "BITCOIND_BLOCK_TIMEOUT"

DEFAULT_BLOCK_TIMEOUT = 120


@dataclass(frozen=True)
class NetworkSpec:
    cln_name: str
    rpc_chain: str
    conf_flag: Optional[str]
    default_rpc_port: int
    can_mine_via_rpc: bool


NETWORKS: Dict[str, NetworkSpec] = {
    "bitcoin": NetworkSpec("bitcoin", "main", None, 8332, False),
    "mainnet": NetworkSpec("bitcoin", "main", None, 8332, False),
    "testnet": NetworkSpec("testnet", "test", "testnet=1", 18332, False),
    "testnet3": NetworkSpec("testnet", "test", "testnet=1", 18332, False),
    "testnet4": NetworkSpec("testnet4", "testnet4", "testnet4=1", 48332, False),
    "signet": NetworkSpec("signet", "signet", "signet=1", 38332, False),
    "regtest": NetworkSpec("regtest", "regtest", "regtest=1", 18443, True),
}


def external_bitcoind_enabled() -> bool:
    """True when GL should use an external bitcoind."""
    return os.environ.get(ENV_ENABLE, "0") == "1"


class ReconnectingProxy:
    """JSON-RPC client that opens a fresh connection for every call."""

    def __init__(self, service_url: str, timeout: int = 60):
        self._service_url = service_url
        self._timeout = timeout

    def __getattr__(self, name: str) -> Any:
        if name.startswith("__") and name.endswith("__"):
            raise AttributeError(name)

        def call(*args: Any) -> Any:
            proxy = RawProxy(service_url=self._service_url, timeout=self._timeout)
            return proxy._call(name, *args)

        call.__name__ = name
        return call


class ExternalBitcoinD:
    """Network-agnostic stand-in for `pyln.testing.utils.BitcoinD`."""

    # Seconds between polls while waiting on the remote node.
    poll_interval: float = 2.0

    def __init__(
        self,
        network: str,
        rpc_host: str = "127.0.0.1",
        rpc_port: Optional[int] = None,
        rpc_user: str = "rpcuser",
        rpc_password: str = "rpcpass",
        wallet: Optional[str] = None,
        bitcoin_dir: Optional[Union[str, Path]] = None,
        can_mine: Optional[bool] = None,
        block_timeout: int = DEFAULT_BLOCK_TIMEOUT,
    ):
        key = network.lower()
        if key not in NETWORKS:
            raise ValueError(
                f"Unsupported network '{network}'. Choose from: {', '.join(sorted(NETWORKS))}"
            )

        self.spec: NetworkSpec = NETWORKS[key]
        self.network: str = self.spec.cln_name
        self.rpc_host = rpc_host
        self.rpcport: int = rpc_port if rpc_port is not None else self.spec.default_rpc_port
        self.rpc_user = rpc_user
        self.rpc_password = rpc_password
        self.wallet = wallet
        # A custom signet whose challenge you control can be mined over RPC.
        self.can_mine = self.spec.can_mine_via_rpc if can_mine is None else can_mine
        self.block_timeout = block_timeout
        self.proxies: List[BitcoinRpcProxy] = []

        self._tmpdir: Optional[tempfile.TemporaryDirectory] = None
        if bitcoin_dir is None:
            self._tmpdir = tempfile.TemporaryDirectory(prefix=f"gl-ext-{self.network}-")
            self.bitcoin_dir = Path(self._tmpdir.name)
        else:
            self.bitcoin_dir = Path(bitcoin_dir)
            self.bitcoin_dir.mkdir(parents=True, exist_ok=True)

        self.conf_file = str(self.bitcoin_dir / "bitcoin.conf")
        self._write_client_conf()

        self.rpc = ReconnectingProxy(self.service_url)

    @classmethod
    def from_env(cls, bitcoin_dir: Optional[Union[str, Path]] = None) -> "ExternalBitcoinD":
        """Build an instance from `BITCOIND_*` environment variables."""

        port_raw = os.environ.get(ENV_PORT)
        can_mine_raw = os.environ.get(ENV_CAN_MINE)
        return cls(
            network=os.environ.get(ENV_NETWORK, os.environ.get("TEST_NETWORK", "regtest")),
            rpc_host=os.environ.get(ENV_HOST, "127.0.0.1"),
            rpc_port=int(port_raw) if port_raw else None,
            rpc_user=os.environ.get(ENV_USER, "rpcuser"),
            rpc_password=os.environ.get(ENV_PASSWORD, "rpcpass"),
            wallet=os.environ.get(ENV_WALLET) or None,
            bitcoin_dir=bitcoin_dir,
            can_mine=None if can_mine_raw is None else can_mine_raw == "1",
            block_timeout=int(os.environ.get(ENV_BLOCK_TIMEOUT, DEFAULT_BLOCK_TIMEOUT)),
        )

    @property
    def service_url(self) -> str:
        base = f"http://{self.rpc_user}:{self.rpc_password}@{self.rpc_host}:{self.rpcport}"
        return f"{base}/wallet/{self.wallet}" if self.wallet else base

    def _write_client_conf(self) -> None:
        """Write a client-side bitcoin.conf for python-bitcoinlib."""

        lines = [self.spec.conf_flag] if self.spec.conf_flag else []
        lines += [
            f"rpcconnect={self.rpc_host}",
            f"rpcport={self.rpcport}",
            f"rpcuser={self.rpc_user}",
            f"rpcpassword={self.rpc_password}",
        ]
        Path(self.conf_file).write_text("\n".join(lines) + "\n", encoding="utf-8")

    def lightning_opts(self) -> Dict[str, Any]:
        """CLN options to talk to this bitcoind directly (no proxy)."""
        return {
            "network": self.network,
            "bitcoin-rpcconnect": self.rpc_host,
            "bitcoin-rpcport": self.rpcport,
            "bitcoin-rpcuser": self.rpc_user,
            "bitcoin-rpcpassword": self.rpc_password,
        }

    def start(self, wait_timeout: int = 30) -> None:
        """Check that bitcoind is reachable, on the right chain and synced."""

        deadline = time.time() + wait_timeout
        last_err: Optional[Exception] = None

        while time.time() < deadline:
            try:
                info = self.rpc.getblockchaininfo()
            except (OSError, ValueError, JSONRPCError) as exc:
                last_err = exc
                time.sleep(self.poll_interval)
                continue

            chain = info.get("chain")
            if chain != self.spec.rpc_chain:
                raise RuntimeError(
                    f"Network mismatch: configured for '{self.network}' "
                    f"(expected chain='{self.spec.rpc_chain}'), but remote bitcoind "
                    f"reported chain='{chain}'."
                )

            if info.get("initialblockdownload") and not self.can_mine:
                raise RuntimeError(
                    f"External bitcoind on {chain} is still in initial block download "
                    f"({info.get('blocks')}/{info.get('headers')}); wait for it to sync."
                )
            logger.info(
                "Connected to external bitcoind (%s) at %s:%s [blocks=%s]",
                chain, self.rpc_host, self.rpcport, info.get("blocks"),
            )
            return

        raise RuntimeError(
            f"Could not reach external bitcoind at {self.rpc_host}:{self.rpcport}: {last_err}"
        )

    def stop(self) -> None:
        """Stop our proxies and remove local files. Never stops bitcoind."""
        for p in self.proxies:
            p.stop()
        self.proxies = []
        if self._tmpdir is not None:
            self._tmpdir.cleanup()
            self._tmpdir = None

    def get_proxy(self) -> BitcoinRpcProxy:
        """Start a local proxy forwarding to this bitcoind."""
        proxy = BitcoinRpcProxy(self)
        self.proxies.append(proxy)
        proxy.start()
        return proxy

    def getnewaddress(self) -> str:
        return self.rpc.getnewaddress()

    def wallet_balance(self) -> float:
        """Spendable balance of the configured wallet, in BTC."""
        return float(self.rpc.getbalance())

    def _wait_for_mempool(self, wait_for_mempool: Union[int, str, List[str]]) -> None:
        if isinstance(wait_for_mempool, str):
            wait_for_mempool = [wait_for_mempool]
        deadline = time.time() + 60
        while time.time() < deadline:
            mempool = self.rpc.getrawmempool()
            if isinstance(wait_for_mempool, list):
                if all(txid in mempool for txid in wait_for_mempool):
                    return
            elif len(mempool) >= wait_for_mempool:
                return
            time.sleep(self.poll_interval)
        raise TimeoutError(f"Transactions {wait_for_mempool} never reached the mempool")

    def generate_block(
        self,
        numblocks: int = 1,
        wait_for_mempool: Union[int, str, List[str]] = 0,
        to_addr: Optional[str] = None,
        needfeerate: Optional[float] = None,
    ) -> List[str]:
        """Mines over RPC when possible (regtest, or `can_mine=True`).
        Otherwise waits for `numblocks` real blocks and, if txids were
        given, for those txids to leave the mempool (i.e. be confirmed).
        """

        if wait_for_mempool:
            self._wait_for_mempool(wait_for_mempool)

        if self.can_mine:
            if needfeerate is not None:
                logger.warning("needfeerate is ignored by ExternalBitcoinD")
            addr = to_addr or self.getnewaddress()
            return self.rpc.generatetoaddress(numblocks, addr)

        start_height = self.rpc.getblockcount()
        target = start_height + numblocks
        txids = [wait_for_mempool] if isinstance(wait_for_mempool, str) else (
            wait_for_mempool if isinstance(wait_for_mempool, list) else []
        )
        logger.info(
            "Waiting for %s %s block(s) (height %s -> %s)",
            numblocks, self.network, start_height, target,
        )

        deadline = time.time() + self.block_timeout * numblocks
        while time.time() < deadline:
            height = self.rpc.getblockcount()
            if height >= target:
                mempool = self.rpc.getrawmempool()
                if not any(txid in mempool for txid in txids):
                    return [self.rpc.getblockhash(h) for h in range(start_height + 1, height + 1)]
            time.sleep(self.poll_interval)

        raise TimeoutError(
            f"Timed out waiting for {self.network} height {target} "
            f"(current={self.rpc.getblockcount()})"
        )

    generateblock = generate_block
