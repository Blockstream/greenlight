from gltesting.fixtures import *
from rich.pretty import pprint

def test_scheduler_start(scheduler):
    pass


def test_scheduler_register(scheduler, clients):
    c = clients.new()
    r = c.register(configure=True)
    assert((c.directory / "device.crt").exists())
    assert((c.directory / "device-key.pem").exists())
    pprint(r)


def test_scheduler_recover(scheduler, clients):
    c = clients.new()
    r = c.register(configure=False)
    assert(not (c.directory / "device.crt").exists())
    assert(not (c.directory / "device-key.pem").exists())
    r = c.recover(configure=True)

    assert((c.directory / "device.crt").exists())
    assert((c.directory / "device-key.pem").exists())

def test_scheduler_recover_unknown_node(scheduler, clients):
    c = clients.new()
    with pytest.raises(Exception, match="No node with node_id"):
        c.recover(configure=False)


def test_scheduler_duplicate_node(scheduler, clients):
    """The scheduler must fail duplicate register calls
    """
    c = clients.new()
    r = c.register(configure=False)
    with pytest.raises(Exception):
        r = c.register(configure=False)
