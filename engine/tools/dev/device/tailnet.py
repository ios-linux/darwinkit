"""pymobiledevice3's RemotePairing tunnel to a phone at a routed address, for `x86sim dev device` (core
dev/device/tunnel.rs). Runs in pymobiledevice3's venv, as root (the tunnel's TUN device).

  tailnet.py UDID HOST PORT|scan HOLD   prints "RSD <address> <port>", then holds the tunnel HOLD seconds
  tailnet.py host-id                    the host identifier pymobiledevice3 pairs this host with
"""
import asyncio
import sys


async def tunnel(udid, host, port, hold):
    from pymobiledevice3.remote.common import TunnelProtocol
    from pymobiledevice3.remote.tunnel_service import RemotePairingTunnelService, start_tunnel_over_remotepairing

    last = None
    for p in range(49152, 49168) if port == "scan" else [int(port)]:
        svc = RemotePairingTunnelService(udid, host, p)
        try:
            await asyncio.wait_for(svc.connect(autopair=False), timeout=20)
            break
        except (OSError, TimeoutError, asyncio.TimeoutError) as e:
            last = e
    else:
        sys.exit(f"no RemotePairing service answered on {host}: {last!r}")
    # TCP needs TLS-PSK ciphers (Python 3.13+); older Pythons use QUIC, as pymobiledevice3 does
    proto = TunnelProtocol.TCP if sys.version_info >= (3, 13) else TunnelProtocol.QUIC
    async with start_tunnel_over_remotepairing(svc, protocol=proto) as t:
        print(f"RSD {t.address} {t.port}", flush=True)
        await asyncio.sleep(hold)


if sys.argv[1:] == ["host-id"]:
    from pymobiledevice3.pair_records import generate_host_id

    print(generate_host_id())
else:
    asyncio.run(tunnel(sys.argv[1], sys.argv[2], sys.argv[3], int(sys.argv[4])))
