import os
from dataclasses import dataclass
from typing import List, Optional

ENV_ADVERTISE_HOST = "GL_ADVERTISE_HOST"
ENV_BIND_HOST = "GL_BIND_HOST"
ENV_SCHEDULER_PORT = "GL_SCHEDULER_PORT"

DEFAULT_ADVERTISE_HOST = "localhost"
DEFAULT_BIND_HOST = "127.0.0.1"
_WILDCARD_HOSTS = ("0.0.0.0", "::")

@dataclass(frozen=True)
class Exposure:
    """Network exposure of the scheduler and the nodes
    to serve clients in other machines"""

    advertise_host: str = DEFAULT_ADVERTISE_HOST
    bind_host: str = DEFAULT_BIND_HOST
    scheduler_port: Optional[int] = None

    @classmethod
    def from_env(cls) -> "Exposure":
        """Read the exposure from environment"""
        port = os.environ.get(ENV_SCHEDULER_PORT)
        advertise_host = os.environ.get(ENV_ADVERTISE_HOST) or DEFAULT_ADVERTISE_HOST
        bind_host = os.environ.get(ENV_BIND_HOST) or DEFAULT_BIND_HOST
        scheduler_port=int(port) if port else None
        return cls(
            advertise_host,
            bind_host,
            scheduler_port
        )

    def uri(self, port: int) -> str:
        """gRPC URI handled out to clients for a service on `port`"""
        return f"https://{self.advertise_host}:{port}"

    @property
    def probe_host(self) -> str:
        """Host to check a local listener on"""
        return "localhost" if self.bind_host in _WILDCARD_HOSTS else self.bind_host

    @property
    def cert_hosts(self) -> List[str]:
        """Subject alternative names for server certificates"""
        hosts = ["localhost"]
        if self.advertise_host not in hosts:
            hosts.append(self.advertise_host)
        return hosts
