# Rassberg: plan

A private market, portfolio and life-data terminal on two Raspberry Pi 5 (8 GB).

## Outcome and acceptance

| # | Must hold | Checked by |
|---|---|---|
| 1 | Website is up on `clip-scout`, HTTPS, password protected, LAN/VPN only | HTTP probe, screenshot |
| 2 | Live prices: crypto by websocket, equities/ETF/index/FX/commodities by polling | SYS screen feed ages |
| 3 | Both nodes hold the same data and the same semantic index | row counts on both nodes |
| 4 | Scout down: pulse keeps ingesting and serving, scout catches up afterwards | failover drill |
| 5 | Accounts: Binance, Revolut X, Robinhood crypto, Phantom/Solana, EVM, BTC, banks (Enable Banking), CSV | signing tests; live only with the owner's keys |
| 6 | Paper trading learns from every closed trade; changes promoted only on unseen data | unit tests, generation log |
| 7 | Survives reboot, no root needed, FLASH keeps running | systemd user units, FLASH health |

## Nodes

- **alpha = clip-scout** (.105, 64 GB, fan): ingest, primary database, website, account sync, paper trading.
- **beta = clip-pulse** (.237, 32 GB, fan): full replica, strategy search when cool enough, standby ingest and website.

One Rust binary, role set in `rassberg.toml`. Each node pulls changed rows from the other over TLS signed
with a cluster key; last writer wins per row, so replication is symmetric and self-healing.

## Data

SQLite (WAL). `obj` holds every entity as JSON by (kind, id), `bar` holds price and telemetry series, `vec` and
`doc_fts` form the semantic index (potion-base-8M static embeddings, 256-d, quantised to int8, brute-force scan).

## Learning, stated precisely

1. A fixed bank of simple published strategies (trend, breakout, mean reversion, volatility targeting).
2. A Hedge learner with fixed share reweights them per asset after every bar, using only past bars.
3. Both nodes mutate the learner's settings ("genome") and share their best find; only the node in charge tests it on
   held-out data. A challenger replaces the champion only if it wins on held-out
   recent data in a paired block bootstrap at p <= 0.0033, with at most 30 such tests in 90 days, so the chance of any
   false promotion in that window stays at or below 10 %.
4. Each closed paper trade updates a bounded size multiplier for its strategy family and regime, and is stored as a
   searchable lesson.

This controls overfitting. It does not promise profit, and the UI always shows buy-and-hold next to the strategy.

## Money safety

- Paper by default. Live Binance spot orders need `live_trading = true` in the node's config file, a per-order cap and
  a typed confirmation. Nothing trades real money automatically.
- API keys are encrypted at rest. Binance keys with withdrawal permission are refused.
- The server rejects any client address that is not private, loopback or CGNAT (Tailscale).

## OS rebuild

Needs the owner's sudo password or the SD cards, so it ships as a kit in `deploy/os`. Backup of FLASH data comes first.
