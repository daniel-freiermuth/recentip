Reconnecting a TCP client from a fixed (bound) local port to the same server
(researched 2026-12, Linux 7.3, `tcp_tw_reuse=2`, `tcp_timestamps=1`):

- Old connection still in FIN_WAIT (client closed, server has not closed yet):
  `bind` (with SO_REUSEADDR) succeeds, `connect` fails with `EADDRNOTAVAIL`
  (errno 99), on loopback and on a non-loopback address alike.
- Old connection in TIME_WAIT (both sides closed): immediate `bind` + `connect`
  succeeds, also on a non-loopback address. For an explicitly bound port the
  kernel accepts a TIME_WAIT 4-tuple whenever TCP timestamps are on,
  independent of `tcp_tw_reuse`.
- BSD-derived stacks (QNX io-pkt) were not tested; they may refuse the
  TIME_WAIT 4-tuple for 2*MSL.

Consequence for the runtime: closing a dedicated subscription connection on
`Subscription` drop makes `drop(sub); subscribe(same fixed TCP port)` fail
with `AddrNotAvailable` (5/5 in `real_network`), because the runtime handles
the re-subscribe before the server has closed its end. The pool therefore
keeps such connections open. A fixed-port Subscribe picks its slot by port
(`RuntimeState::allocate_tcp_conn_key_for_port`): the free slot whose
connection is bound to that port, else an empty slot. Nothing is closed for
it: an unused connection may still carry method calls (the RPC path sends
over any connection to the server), and an open connection holding the port
would make a fresh connect from it fail with `AddrNotAvailable` anyway.
