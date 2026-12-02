import logging
import os
import threading
import re
import time
from dataclasses import dataclass
from typing import Tuple

from pyln.client import RpcError
from gltesting.scheduler import Node, NodeHook

logger = logging.getLogger(__name__)

ENV_PEERS = "GL_PEERS"
SIGNER_ATTACHED = re.compile(r"New signer with hsm_id=\d+ attached")
POLL_INTERVAL = 0.5

@dataclass(frozen=True)
class PeerAddr:
    """A peer given as `<node_id>@<host>:<port>`"""

    node_id: str
    addr: str

    @classmethod
    def parse(cls, value: str) -> "PeerAddr":
        node_id, sep, addr = value.strip().partition("@")
        host, colon, port = addr.rpartition(":")

        if not sep or len(node_id) != 66 or not colon or not host or not port.isdigit():
            raise ValueError(f"Expected <node_id>@<host>:<port>, got {value!r}")
        return cls(node_id=node_id.lower(), addr=addr)


def parse_peers(value: str) -> Tuple[PeerAddr, ...]:
    """Parse comma-separated list of peers"""
    return tuple(PeerAddr.parse(v) for v in value.split(",") if v.strip())

def peers_from_env() -> Tuple[PeerAddr, ...]:
    """Parse `GL_PEERS` env var"""
    return parse_peers(os.environ.get(ENV_PEERS, ""))

def wait_for_signer(node: Node, offset: int) -> bool:
    """Wait until a signer attaches, scanning node's logs from `offset`"""

    pending = b""
    with open(node.process.stdout_filename, "rb") as log:
        log.seek(offset)
        while node.process.proc.poll() is None:
            pending += log.read()
            *lines, pending = pending.split(b"\n")
            if any(SIGNER_ATTACHED.search(l.decode(errors="replace")) for l in lines):
                return True
            time.sleep(POLL_INTERVAL)
    return False

def connect_peers(node: Node, peers: Tuple[PeerAddr,...], offset: int) -> None:
    """Connect `node` to each peer once its signer attaches"""
    if not wait_for_signer(node, offset):
        logger.info(f"Node {node.node_id.hex()} stopped before a signer attached")
        return
    rpc = node.rpc()
    for peer in peers:
        try:
            rpc.connect(f"{peer.node_id}@{peer.addr}")
        except RpcError as e:
            logger.warning(f"Could not connect to {peer.node_id}@{peer.addr}: {e}")
            continue
        logger.info(f"Connect {node.node_id.hex()} to {peer.node_id}@{peer.addr}")


def peer_connector(peers: Tuple[PeerAddr, ...]) -> NodeHook:
    """A node-started hook connecting every new node to `peers`"""
    def hook(node: Node) -> None:
        offset = os.path.getsize(node.process.stdout_filename)
        threading.Thread(
            target=connect_peers,
            args=(node, peers, offset),
            name=f"peer-{node.node_id.hex()[:8]}",
            daemon=True
        ).start()
    return hook
