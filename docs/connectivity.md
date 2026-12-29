# When a download won't start

Keep the sender running and copy its latest command. Restarting the sender
can change the port. The receiver needs a route to a peer that can provide
both the torrent metadata and the file pieces. A magnet, short code,
tracker reply or other rendezvous can identify the transfer without
establishing that route.

## Read the receiver's setup messages

| Step | What to check |
| --- | --- |
| Looking for peers | No peer connection attempt yet. For a tracker, check that both machines can reach the tracker embedded in the magnet. For DHT, allow UDP and give the sender time to announce. |
| Connecting to a peer | The receiver has an address to try. Check the port, route and firewall using the table below. A stale address or an offline sender can look like a firewall problem. |
| Waiting for torrent metadata | At least one TCP connection opened. The peer may have disconnected, may lack metadata exchange support, or may be serving another magnet. Check the link with the sender. |
| Waiting for the first file data | The receiver has the file list and has finished preparing local files. Keep a seed with the missing pieces online. It must still be reachable for file transfer. |

The receiver allows **300 seconds per setup step**. Pass a positive
number of seconds to change this, for example
`ezt --timeout 60 'magnet:?xt=...'`. A refused connection can fail sooner
if there are no more addresses to try. Local file checks and transfers
after the first payload bytes have no setup deadline. Ctrl-C cancels a
download.

## Choose a reachable path

| Network | What can work |
| --- | --- |
| Same LAN | Use `--lan` on the sender. Keep both devices on the same subnet and off isolated guest Wi-Fi. Allow the sender's TCP port from the receiver. No internet access or router port mapping is needed. |
| Routed network or VPN | Use `--direct` with a sender address the receiver can route to. Check that both directions have routes and the network permits peer traffic. |
| Global IPv6 on both machines | Use a reachable IPv6 address and allow the sender's TCP port in both host and router firewalls. A link-local address works only on its local link. An IPv4-only receiver needs an IPv4 path. |
| Home router with public IPv4 | Choose a fixed sender port such as `--port 51413`. Forward that same external TCP port to the sender's LAN address and port. Use a tracker or DHT for public data, or supply the public endpoint in a direct link. A private LAN address won't work across the internet. |
| Two routers doing NAT | Both layers need matching mappings. If you control only one layer, ask the upstream administrator for a mapping or choose another path. |
| Carrier-grade NAT (CGNAT) | The provider controls the outer mapping. A home router rule alone cannot open it. Ask the provider about a public address or inbound mapping, use reachable IPv6, or put both machines on a suitable shared network. |

Limit any firewall exception to the intended receiver where possible,
and remove temporary rules afterwards. BitTorrent peers can read and
redistribute the files. Keep sensitive data off public swarms.

### Why automatic traversal can fail

A gateway supporting [PCP](https://www.rfc-editor.org/rfc/rfc6887.html)
or UPnP can sometimes create a temporary port mapping. This depends on
gateway policy and an accessible path through every upstream NAT, including
any [provider NAT](https://www.rfc-editor.org/rfc/rfc6888.html). ezt
doesn't change router settings.

[Hole punching](https://www.rfc-editor.org/rfc/rfc5128.html#section-3.3)
requires coordinated outbound traffic and compatible address mappings and
filtering. A router may allocate a different external port for each
destination. Learning an address from a rendezvous service then gives the
other peer the wrong port. [TCP simultaneous open](https://www.rfc-editor.org/rfc/rfc5128.html#section-3.4)
also needs support along the path. ezt doesn't coordinate hole punching. If neither peer accepts
incoming connections, choose a reachable network or change the network
configuration. Increasing the timeout won't open a blocked port.

## Relays and consent

ezt has no file relay and never switches to one on timeout. LAN mode
stays local, even if someone appends a tracker to the link. A tracker
or DHT can expose the torrent hash and peer addresses during discovery.
It doesn't carry the file contents.

A [relay](https://www.rfc-editor.org/rfc/rfc8656.html) could carry data
when both machines can only connect out. A 1 GiB copy would cost the
relay roughly 1 GiB of inbound and 1 GiB of outbound traffic, plus
protocol overhead and retries. Each additional copy adds similar traffic.
Throughput depends on both legs and the relay's capacity.

An operator can observe addresses, timing and volume. With ordinary
unencrypted BitTorrent the operator could also inspect filenames and
content. Any future relay would need explicit consent from both parties
before forwarding data, with the operator, costs and privacy terms shown
up front. It would also need authenticated end-to-end encryption. Check
the routing and privacy policy of any VPN you choose separately.
