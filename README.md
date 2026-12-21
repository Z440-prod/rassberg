<div align="center">

<img src="ui/icon.svg" width="88" alt="">

# Rassberg

**A private Bloomberg-style terminal that runs on two Raspberry Pi 5.**<br>
Markets, portfolio, banking, life data and a trading learner that has to prove itself first.

![Rust](https://img.shields.io/badge/Rust-2024_edition-ff9f1a?style=flat-square&labelColor=0d0d0f)
![Raspberry Pi 5](https://img.shields.io/badge/2_×_Raspberry_Pi_5-8_GB-e8467c?style=flat-square&labelColor=0d0d0f)
![Cloud](https://img.shields.io/badge/cloud-none-00d162?style=flat-square&labelColor=0d0d0f)
![Trading](https://img.shields.io/badge/trading-paper_by_default-4c9dff?style=flat-square&labelColor=0d0d0f)

<img src="docs/img/demo.gif" width="860" alt="The home, chart and learner screens opening one after another">

</div>

## What it does

- **Live markets.** Coins stream in over a websocket; stocks, funds, indices, currencies and commodities are polled.
- **All your money in one place.** Read-only links for Binance, Revolut X, Robinhood Crypto, Phantom, Ethereum, Bitcoin
  and banks through Enable Banking. Trade Republic and Robinhood stocks come in as CSV.
- **A learner on paper money.** Both Pis search for better strategy settings whenever they are cool enough. A new version
  takes over only if it wins on data the search never saw.
- **Search by meaning.** News, research papers, trades, lessons and notes share one semantic index on the Pi itself.
- **Two nodes, one terminal.** Each Pi holds a full copy. If the first goes quiet, the second takes over in about
  90 seconds and hands back when it returns.
- **Life data.** Log sleep, mood or anything countable, or let a phone send it, and see what moves together.

## A look around

| Chart | Learner |
|:---:|:---:|
| <img src="docs/img/chart.webp" alt="Candle chart with averages and volume"> | <img src="docs/img/brain.webp" alt="Learner against simply holding, with the evidence beside it"> |
| **Home** | **Long-term plan** |
| <img src="docs/img/home.webp" alt="Home screen with paper accounts and market tiles"> | <img src="docs/img/plan.webp" alt="Savings plan with weak, middle and strong outcomes"> |

<div align="center">
<img src="docs/img/phone-home.webp" width="200" alt="Home on a phone"> <img src="docs/img/phone-chart.webp" width="200" alt="Chart on a phone"> <img src="docs/img/phone-trade.webp" width="200" alt="Paper trading on a phone"> <img src="docs/img/phone-more.webp" width="200" alt="All screens on a phone">
</div>

## Fast on purpose

Everything on the Pis is one Rust binary. It compiles for the Pi 5's exact processor with whole-program optimisation,
and it serves the website itself. Measured over a home network on 21 December 2026, answers compressed:

| Request | Median time | Sent |
|---|---:|---:|
| Home screen data | 1.6 ms | 2.4 KB |
| Chart, newest 700 bars with model view and news | 3.7 ms | 21 KB |
| Search by meaning | 3.2 ms | 19 KB |
| The whole interface code | 0.8 ms | 23 KB |

The browser part is small plain JavaScript with no framework. Animations use only opacity, transform and clip-path, so
the phone or laptop draws them and the Pis do no extra work. They switch off with the system's reduced-motion setting.

## How it fits together

```mermaid
flowchart LR
  subgraph out [Outside]
    M[Binance, Yahoo, ECB,<br>US Treasury, arXiv, news]
    A[Your accounts<br>read-only]
  end
  subgraph scout [Pi 1: scout, in charge]
    I[Live data] --> D[(SQLite<br>prices, documents, vectors)]
    D --> W[Website]
    D --> P[Paper trading]
    S1[Strategy search] <--> D
  end
  subgraph pulse [Pi 2: pulse, standing by]
    D2[(Full copy)] <--> S2[Strategy search]
    D2 --> W2[Website]
  end
  M --> I
  A --> I
  D <-->|signed, over TLS| D2
  W --> U[Phone or laptop<br>at home or by VPN]
```

## Honest numbers

**No trading edge has been shown.** On held-out data the daily learner scores a Sharpe ratio of 0.50 against 0.47 for
simply holding the same assets, which is too close to call. The hourly crypto rules lose: −1.41 against −1.16. The
backtest also uses today's watchlist, which flatters both sides. The interface always shows holding next to the learner.

A new version is promoted only at p ≤ 0.0033 on unseen data, with at most 30 such tests in 90 days. That keeps the chance
of any false promotion in that window at or below 10 %.

This is a personal tool, not financial advice.

## Safety

- Paper money by default. A real Binance order needs `live_trading = true` on the Pi, stays under a fixed limit and asks
  for a typed confirmation. Nothing trades real money by itself.
- Account keys are encrypted at rest. A Binance key that can withdraw is refused.
- The site has a password and answers only private addresses. Do not forward its port to the internet; use a VPN.

## Run it

You need two Raspberry Pi 5 with 64-bit Raspberry Pi OS and SSH keys, and a Linux PC with Rust and an ARM C compiler.

```bash
# the language model for search (MIT), kept out of this repository
mkdir -p model && cd model
B=https://huggingface.co/minishlab/potion-base-8M/resolve/bf8b056651a2c21b8d2565580b8569da283cab23
curl -LO $B/model.safetensors && curl -LO $B/tokenizer.json && cd ..

cargo test                                             # the tests
cargo build && python3 -I tests/mock_connectors.py     # account links against a local stand-in
deploy/build-arm64.sh                                  # build for the Pi
ALPHA=<pi 1> BETA=<pi 2> RUSER=<user> KEY=<ssh key> deploy/deploy.sh
```

`build-arm64.sh` expects its ARM compiler at `~/.flash-toolchain/bin/zcc-aarch64`; change that line for your own.
`deploy.sh` runs the tests first and touches nothing if one fails. It keeps data and settings on every update.

On a Pi: `systemctl --user status rassberg`, settings in `~/rassberg/rassberg.toml`, previous version in
`~/rassberg/rassberg.previous`.

<details>
<summary><b>What is in here</b></summary>

| Path | What it is |
|---|---|
| [`src/market.rs`](src/market.rs), [`src/feeds.rs`](src/feeds.rs) | live prices, history, news and research |
| [`src/brain.rs`](src/brain.rs) | strategies, learner, search, promotion test |
| [`src/paper.rs`](src/paper.rs) | paper trading, portfolio, risk, long-term plan |
| [`src/accounts.rs`](src/accounts.rs) | exchange, wallet, bank and CSV links |
| [`src/db.rs`](src/db.rs), [`src/embed.rs`](src/embed.rs) | storage, copy between the Pis, semantic index |
| [`src/web.rs`](src/web.rs), [`src/secure.rs`](src/secure.rs) | website, sign-in, encryption |
| [`ui/`](ui) | the interface |
| [`deploy/`](deploy), [`deploy/os/`](deploy/os) | install scripts, Raspberry Pi OS rebuild |
| [`docs/PLAN.md`](docs/PLAN.md) | design decisions and acceptance checks |

</details>

## Known limits

- The account links pass a local stand-in that checks every signature on its own. They have not been used with a real
  account yet.
- Robinhood stocks and Trade Republic have no public API that was found, so they come in as CSV.
- Ethereum tokens, Bitcoin xpubs, options and margin are not read.
- The Yahoo endpoints are unofficial, meant for personal use, and can change or stop. The System screen shows the state
  of every source.

## Credits

Typeface: [Figtree](https://github.com/erikdkennedy/figtree) by Erik Kennedy, under the
[SIL Open Font License](ui/fonts/OFL.txt). Search model:
[potion-base-8M](https://huggingface.co/minishlab/potion-base-8M) by Minish, MIT.
