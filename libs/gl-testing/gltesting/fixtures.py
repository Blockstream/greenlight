# Pytest fixtures
from rich.pretty import pprint
import tempfile
from .scheduler import Scheduler
from gltesting.clients import Clients, Client
from ephemeral_port_reserve import reserve
import pytest
from gltesting import certs
from gltesting.identity import Identity
import os
from pathlib import Path
import logging
import sys
from pyln.testing.fixtures import (
    teardown_checks,
    node_cls,
    test_name,
    executor,
    db_provider,
    test_base_dir,
    jsonschemas,
)
from pyln.testing.fixtures import bitcoind as _pyln_bitcoind
from pyln.testing.utils import TEST_NETWORK
from bitcoin.rpc import JSONRPCError
from gltesting.network import node_factory
from gltesting.external_bitcoind import ExternalBitcoinD, external_bitcoind_enabled
from pyln.testing.fixtures import directory as str_directory
from decimal import Decimal
from gltesting.grpcweb import GrpcWebProxy, NodeHandler
from gltesting.lnurl_server import LnurlServer
from gltesting.exposure import Exposure
from gltesting.peers import peers_from_env, peer_connector
from clnvm import ClnVersionManager
import glclient


logging.basicConfig(level=logging.DEBUG, stream=sys.stdout)
logging.getLogger().addHandler(logging.StreamHandler(sys.stdout))
logging.getLogger("sh").setLevel(logging.ERROR)
logging.getLogger("hpack").setLevel(logging.ERROR)
logger = logging.getLogger(__name__)


# Bounds for selecting the default CLN version used by the test suite.
#
# The lowest is pinned explicitly: bump it as we drop support for old
# releases. The highest is whatever the gl-client signer (libhsmd) supports,
# so a newer release that has landed in the manifest but for which we are
# still building client/signer support (e.g. v26.06gl1) is never picked up
# automatically. The ``glN`` suffix is ignored when comparing, so the signer
# reporting ``v25.12`` matches ``v25.12gl1``.
LOWEST_SUPPORTED_VERSION = "v23.08"
HIGHEST_SUPPORTED_VERSION = glclient.__version__

@pytest.fixture()
def bitcoind(directory, teardown_checks):
    """The bitcoind backing every node in the test.

    By default this is pyln-testing's own fixture: a fresh regtest
    bitcoind with 101 blocks mined. With `BITCOIND_EXTERNAL=1` it is an
    `ExternalBitcoinD` configured from the `BITCOIND_*` environment
    variables.
    """
    if not external_bitcoind_enabled():
        yield from _pyln_bitcoind.__pytest_wrapped__.obj(directory, teardown_checks)
        return

    btc = ExternalBitcoinD.from_env(bitcoin_dir=Path(directory) / "bitcoind-external")
    # pyln reads TEST_NETWORK at import time for every non-GL node, so
    # it cannot be fixed up here: it has to match up front.
    if btc.network != TEST_NETWORK:
        raise ValueError(
            f"External bitcoind is on '{btc.network}' but TEST_NETWORK='{TEST_NETWORK}'. "
            f"Export TEST_NETWORK={btc.network} before running pytest."
        )
    btc.start()
    if btc.can_mine and btc.rpc.getblockcount() < 101:
        btc.generate_block(101 - btc.rpc.getblockcount())
    elif not btc.can_mine:
        try:
            logger.info("External %s wallet balance: %s BTC", btc.network, btc.wallet_balance())
        except JSONRPCError as e:
            logger.warning("Cannot read external wallet balance (set BITCOIND_WALLET?): %s", e)

    yield btc
    btc.stop()


@pytest.fixture(autouse=True)
def paths():
    """A fixture to ensure that we have all CLN versions and that
    `PATH` points to the latest one.

    If you'd like to test a development version rather than the
    released ones, ensure that its executable path is in the PATH
    before calling `pytest` since this appends to the end.

    """
    vm = ClnVersionManager()

    # Should be a no-op after the first run
    vm.get_all()

    latest = vm.latest_supported(
        LOWEST_SUPPORTED_VERSION, HIGHEST_SUPPORTED_VERSION
    )

    os.environ["PATH"] += f":{latest.bin_path}"

    yield


@pytest.fixture()
def directory(str_directory: str) -> Path:
    return Path(str_directory) / "gl-testing"


@pytest.fixture()
def cert_directory(directory):
    yield directory / "certs"


@pytest.fixture()
def root_id(cert_directory):
    os.environ.update(
        {
            "GL_CERT_PATH": str(cert_directory),
            "GL_CA_CRT": str(cert_directory / "ca.pem"),
        }
    )

    identity = certs.genca("/")

    yield identity


@pytest.fixture()
def scheduler_id(root_id):
    certs.genca("/services")
    id = certs.gencert("/services/scheduler")
    yield id


@pytest.fixture()
def users_id():
    yield certs.genca("/users")


@pytest.fixture()
def nobody_id(users_id):
    identity = certs.gencert("/users/nobody")
    os.environ.update(
        {
            "GL_NOBODY_CRT": str(identity.cert_chain_path),
            "GL_NOBODY_KEY": str(identity.private_key_path),
        }
    )

    yield identity


@pytest.fixture()
def scheduler(scheduler_id, bitcoind):
    grpc_port = Exposure.from_env().scheduler_port or reserve()

    # Use a proxy instead of a direct connection. This allows us to
    # control feerates for GL nodes, and they will match non-GL nodes
    # as well.
    btcproxy = bitcoind.get_proxy()

    # Copied from pyln.testing.utils.NodeFactory.get_node
    feerates = (15000, 11000, 7500, 3750)

    def mock_estimatesmartfee(r):
        params = r["params"]
        if params == [2, "CONSERVATIVE"]:
            feerate = feerates[0] * 4
        elif params == [6, "ECONOMICAL"]:
            feerate = feerates[1] * 4
        elif params == [12, "ECONOMICAL"]:
            feerate = feerates[2] * 4
        elif params == [100, "ECONOMICAL"]:
            feerate = feerates[3] * 4
        else:
            warnings.warn(
                "Don't have a feerate set for {}/{}.".format(
                    params[0],
                    params[1],
                )
            )
            feerate = 42
        return {
            "id": r["id"],
            "error": None,
            "result": {"feerate": Decimal(feerate) / 10**8},
        }

    btcproxy.mock_rpc("estimatesmartfee", mock_estimatesmartfee)

    s = Scheduler(bitcoind=btcproxy, grpc_port=grpc_port, identity=scheduler_id)
    peers = peers_from_env()
    if peers:
        s.node_started_hooks.append(peer_connector(peers))
    logger.debug(f"Scheduler is running at {s.grpc_addr}")
    os.environ.update(
        {
            "GL_SCHEDULER_GRPC_URI": s.grpc_addr,
        }
    )
    s.start()
    yield s

    del os.environ["GL_SCHEDULER_GRPC_URI"]
    s.stop()

    # Check the reporting server to see if there were any failed
    # request resolutions or policies. When testing we bail the test
    # here.

    if s.debugger.reports != []:
        raise ValueError(f"Some signer reported an error: {s.debugger.reports}")


@pytest.fixture()
def clients(directory, scheduler, nobody_id):
    clients = Clients(
        directory=directory / "clients", scheduler=scheduler, nobody_id=nobody_id
    )
    yield clients


@pytest.fixture(scope="session", autouse=True)
def cln_path() -> Path:
    """Ensure that the latest CLN version is in PATH.

    Some tests use the NodeFactory directly, which relies on being
    able to pick a recent CLN version from the `$PATH`. By appending
    at the end we just ensure that there is a CLN version to be found.

    This is our Elephant in Cairo :-)
    https://en.wikipedia.org/wiki/Elephant_in_Cairo
    """
    manager = ClnVersionManager()
    v = manager.latest_supported(
        LOWEST_SUPPORTED_VERSION, HIGHEST_SUPPORTED_VERSION
    )
    os.environ["PATH"] += f":{v.bin_path}"
    return v.bin_path


@pytest.fixture()
def grpc_test_server():
    """Creates a hello world server over grpc to test the web proxy against.

    We explicitly do not use the real protos since the proxy must be
    agnostic.

    """
    import anyio
    from threading import Thread
    import purerpc
    from util.grpcserver import Server

    server = Server()
    logging.getLogger("purerpc").setLevel(logging.DEBUG)
    server.start()

    yield server

    server.stop()


@pytest.fixture()
def grpc_web_proxy(scheduler, grpc_test_server):
    p = GrpcWebProxy(scheduler=scheduler, grpc_port=grpc_test_server.grpc_port)
    p.start()

    yield p

    p.stop()


@pytest.fixture
def node_grpc_web_proxy(scheduler):
    """A grpc-web proxy that knows how to talk to nodes."""
    p = GrpcWebProxy(scheduler=scheduler, grpc_port=0)
    p.handler_cls = NodeHandler
    p.start()

    yield p

    p.stop()


@pytest.fixture
def lnurl_service(node_factory):
    """A CLN-backed LNURL service.

    Spins up a dedicated CLN node and an HTTP server that exposes
    LNURL-pay, LNURL-withdraw and Lightning Address endpoints backed
    by that node. Tests can then open channels to/from this node and
    exercise the full LNURL flow end-to-end.

    Returns an `LnurlServer` instance. Use `.cln_rpc` to access the
    backing CLN node's RPC; `.pay_url`, `.withdraw_url` and
    `.lightning_address` to get the endpoints.
    """
    cln_node = node_factory.get_node(options={"disable-plugin": "cln-grpc"})
    server = LnurlServer(cln_node)
    server.start()
    yield server
    server.stop()


@pytest.fixture
def lsps_server(node_factory):
    """Provision and start an LSPs server."""
    from gltesting import get_plugins_dir

    policy_plugin = get_plugins_dir() / "lsps2_policy.py"

    lsp = node_factory.get_node(
        options={
            "experimental-lsps2-service": None,
            "experimental-lsps2-promise-secret": "A" * 64,
            "important-plugin": policy_plugin,
            "disable-plugin": "cln-grpc",
        }
    )

    # Most of the params below are ignored, this is just a smoke test either way
    pprint(lsp.rpc.lsps2_policy_getpolicy())

    yield lsp
