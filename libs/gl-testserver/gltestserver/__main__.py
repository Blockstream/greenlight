from dataclasses import dataclass
from gltesting import fixtures
from inspect import isgeneratorfunction
from pathlib import Path
from gltesting.external_bitcoind import ExternalBitcoinD
from gltesting.exposure import (
    ENV_ADVERTISE_HOST,
    ENV_BIND_HOST,
    ENV_SCHEDULER_PORT
    )
from gltesting.peers import ENV_PEERS, parse_peers
from pyln.testing.utils import BitcoinD
from rich.console import Console
from rich.logging import RichHandler
from rich.pretty import pprint
from typing import Any, List, Union, Optional
import click
import gltesting
import json
import os
import logging
import tempfile
import time


console = Console()
logging.basicConfig(
    level="DEBUG",
    format="%(message)s",
    datefmt="[%X]",
    handlers=[
        RichHandler(rich_tracebacks=True, tracebacks_suppress=[click], console=console)
    ],
)
logger = logging.getLogger("gltestserver")


@dataclass
class TestServer:
    directory: Path
    bitcoind: Union[BitcoinD, ExternalBitcoinD]
    scheduler: gltesting.scheduler.Scheduler
    finalizers: List[Any]
    clients: gltesting.clients.Clients
    grpc_web_proxy: gltesting.grpcweb.GrpcWebProxy

    def stop(self):
        for f in self.finalizers[::-1]:
            try:
                f()
            except StopIteration:
                continue
            except Exception as e:
                logger.warn(f"Unexpected exception tearing down server: {e}")

    def metadata(self):
        """Construct a dict of config values for this TestServer."""
        cert_path = Path(os.environ.get('GL_CERT_PATH'))
        btc = self.bitcoind
        btc_user = getattr(btc, "rpc_user", "rpcuser")
        btc_pass = getattr(btc, "rpc_password", "rpcpass")
        btc_host = getattr(btc, "rpc_host", "localhost")
        return {
            "network": getattr(btc, "network", "regtest"),
            "scheduler_grpc_uri": self.scheduler.grpc_addr,
            "grpc_web_proxy_uri": f"http://localhost:{self.grpc_web_proxy.web_port}",
            "bitcoind_rpc_uri": f"http://{btc_user}:{btc_pass}@{btc_host}:{btc.rpcport}",
            "cert_path": str(cert_path),
            "ca_crt_path": str(cert_path / "ca.crt"),
            "nobody_crt_path": str(cert_path / "users" / "nobody.crt"),
            "nobody_key_path": str(cert_path / "users" / "nobody-key.pem"),
        }


def build(base_dir: Path):
    # List of teardown functions to call in reverse order.
    finalizers = []

    def callfixture(f, *args, **kwargs):
        """Small shim to bypass the pytest decorator."""
        F = f.__pytest_wrapped__.obj

        if isgeneratorfunction(F):
            it = F(*args, **kwargs)
            v = it.__next__()
            finalizers.append(it.__next__)
            return v
        else:
            return F(*args, **kwargs)

    directory = base_dir / "gl-testserver"

    cert_directory = callfixture(fixtures.cert_directory, directory)
    _root_id = callfixture(fixtures.root_id, cert_directory)
    _users_id = callfixture(fixtures.users_id)
    nobody_id = callfixture(fixtures.nobody_id, cert_directory)
    scheduler_id = callfixture(fixtures.scheduler_id, cert_directory)
    _paths = callfixture(fixtures.paths)
    bitcoind = callfixture(
        fixtures.bitcoind,
        directory=directory,
        teardown_checks=None,
    )
    scheduler = callfixture(
        fixtures.scheduler, scheduler_id=scheduler_id, bitcoind=bitcoind
    )

    clients = callfixture(
        fixtures.clients, directory=directory, scheduler=scheduler, nobody_id=nobody_id
    )

    node_grpc_web_server = callfixture(
        fixtures.node_grpc_web_proxy, scheduler=scheduler
    )

    return TestServer(
        directory=directory,
        bitcoind=bitcoind,
        finalizers=finalizers,
        scheduler=scheduler,
        clients=clients,
        grpc_web_proxy=node_grpc_web_server,
    )


def _validate_peers(ctx: click.Context, param: click.Parameter, value: Optional[str]) -> Optional[str]:
    """Reject malformed --peers at startup instead of at first Schedule"""
    if value:
        try:
            parse_peers(value)
        except ValueError as e:
            raise click.BadParameter(str(e)) from e
    return value


@click.group()
def cli():
    pass


@cli.command()
@click.option(
    "--directory",
    type=click.Path(),
    help="""
      Set the top-level directory for the testserver. This can be used to run
      multiple instances isolated from each other, by giving each isntance a
      different top-level directory. Defaults to '/tmp/'
    """,
)
@click.option(
    '--metadata',
    type=click.Path(),
    help="Where to store the metadata.json and .envrc files"
)
@click.option("--advertise-host", envvar=ENV_ADVERTISE_HOST,
              help="Host or IP clients use to reach the scheduler and nodes. Default: localhost.")
@click.option("--bind-host", envvar=ENV_BIND_HOST,
              help="Interface the nodes listen on, e.g. 0.0.0.0. Default: 127.0.0.1.")
@click.option("--scheduler-port", type=int, envvar=ENV_SCHEDULER_PORT,
              help="Fixed scheduler port. Default: a random free port.")
@click.option("--peers", envvar=ENV_PEERS, callback=_validate_peers,
              help="Comma-separated <node_id>@<host>:<port> peers every node is seeded with.")
def run(directory, metadata=None, advertise_host=None, bind_host=None, scheduler_port=None, peers=None):
    """Start a gl-testserver instance to test against."""
    
    for var, value in (
        (ENV_ADVERTISE_HOST, advertise_host),
        (ENV_BIND_HOST, bind_host),
        (ENV_SCHEDULER_PORT, scheduler_port),
        (ENV_PEERS, peers)
    ):
        if value is not None:
            os.environ[var] = str(value)
    if not directory:
        directory = Path(tempfile.gettempdir())
    else:
        directory = Path(directory)

    metadata = Path(metadata) if metadata else directory
        
    gl = build(base_dir=directory)
    try:
        meta = gl.metadata()
        metafile = metadata / "metadata.json"
        metafile.parent.mkdir(parents=True, exist_ok=True)
        logger.debug(f"Writing testserver metadata to {metafile}")
        with metafile.open(mode="w") as f:
            json.dump(meta, f)

        envfile = metadata / ".env"
        logger.info(f"Writing .env file to {envfile}")
        import textwrap
        with envfile.open(mode="w") as f:
            f.write(textwrap.dedent(f"""
            export GL_SCHEDULER_GRPC_URI={meta['scheduler_grpc_uri']}
            export GL_CERT_PATH={meta['cert_path']}
            export GL_CA_CRT={meta['ca_crt_path']}
            export GL_NOBODY_CRT={meta['nobody_crt_path']}
            export GL_NOBODY_KEY={meta['nobody_key_path']}
            export RUST_LOG=glclient=debub,info
            """))

        pprint(meta)
        logger.info(
            "Server is up and running with the above config values. To stop press Ctrl-C."
        )
        while True:
            time.sleep(1800)
    except Exception as e:
        logger.warning(f"Caught exception running testserver: {e}")
        pass
    finally:
        logger.info("Stopping gl-testserver")
        # Now tear things down again.
        gl.stop()


if __name__ == "__main__":
    cli()
