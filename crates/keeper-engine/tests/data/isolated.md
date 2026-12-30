# BTC isolated margin and funding fixtures

The three vectors in `isolated.json` each start with 10,000 USDC and an empty account. Each covers the first completed trade of one BTC 4h backtest for January–March 2025. Times are UTC milliseconds. Prices, sizes, rates and monetary amounts are decimal strings. A positive size is long. A positive funding amount is a credit.

## Data sources

All files were read at revision `bf46c8c1bf955e1cdfcd74459f5dd28c9a18f3bc`. The backtest engine version is `2026.11.6.6`.

| Source data | File or files | Last change at that revision |
| --- | --- | --- |
| January candles and hourly rates | `candles-BTC-4h-2025-01.json`, `funding-BTC-2025-01.json` | `3f39636f95148917d78983e8b259a9fb6066cbcf` |
| Quantity precision and margin tiers | `market-BTC.json` | `aa272707e7144d10c4525c2e6f0843ba3769d405` |
| First fills and completed trades | The three snapshot files below | `4ec4e48aa7ac5b525613625bbae7b65f614d483e` |

| Vector | Snapshot | Leverage | First trade |
| --- | --- | ---: | --- |
| A | `ema-all-in-40x-liquidated.btc-4h-2025q1.json` | 40 | Long, liquidated in the entry bar |
| B | `ema-trend-40x-isolated.btc-4h-2025q1.json` | 40 | Short, liquidated with cash left outside the position |
| C | `ema-trend.btc-4h-2025q1.json` | 3 | Short, closed at the next reversal |

The backtest settings supply leverage. The first two fills supply the entry and exit prices, sizes and fees. The first completed trade supplies gross PnL, funding, forfeited margin and net PnL. The equity curve confirms the post-liquidation balance for A and B at the end of the exit bar. For C, the balance immediately after closing is initial equity plus the first trade's net PnL, before the next entry.

## Settlement inputs

Each funding row contains the hour, settlement price and hourly rate. The entry occurs at the first row's hour, before that payment. Archive timestamps are rounded down to the hour. The settlement price is the open of the containing 4h candle. Each payment equals the negative of signed size multiplied by settlement price and hourly rate.

| Vector | First hour | Last hour included | Payments | Net funding | Net PnL | Equity after exit |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| A | 1736870400000 | 1736881200000 | 4 | -19.989845137 | -9999.999973 | 0.000027 |
| B | 1736323200000 | 1736841600000 | 145 | 23.465765704409857 | -249.9902705 | 9750.0097295 |
| C | 1736323200000 | 1736866800000 | 152 | 24.342279287159857 | -86.766001790840143 | 9913.233998209159857 |

The first 145 settlements of B and C are identical. All three use the first maintenance tier at 1.25%. The initial margin is entry notional divided by leverage. The position absorbs both entry fees and subsequent funding. The outside balance is initial equity less initial margin. Decimal division uses 20 fractional places with half-up rounding for the derived margin and threshold fields. The thresholds are derived values. The exit prices and sizes are snapshot strings.

## Timing and execution differences

- **A** uses the low of 95320 in the bar starting at 1736870400000. The coarse backtest debits all four hours before testing the low. The exit timestamp identifies the bar, so three funding hours appear later than that timestamp. The first mark probe of 95383 leaves the position open. The second at 95382 triggers liquidation after all four debits.
- **B** uses the high of 97300 in the bar starting at 1736841600000. Only the opening hour's credit of 0.12396512075 survives. The three deferred credits are discarded when the position closes. The first mark probe of 96938 leaves the position open. The second at 96939 triggers liquidation.
- **C** closes at the open of the bar starting at 1736870400000, before that hour's settlement. The exit price of 96506 includes the original execution adjustment. The separate reversal entry falls outside this vector.
- **Price inputs** use archived opens as substitutes for oracle prices. The mark probes bracket the derived liquidation threshold using adjacent integer prices. They are synthetic inputs. The original bar extremes establish the crossing without identifying its exact time.
- **Liquidation settlement** uses the backtest's immediate backstop assumption. The long exit rounds down and the short exit rounds up. Both have zero closing fees and forfeit the remaining isolated balance after gross PnL. Actual exchange liquidation can first execute against the book and return residual collateral. [Liquidations](https://hyperliquid.gitbook.io/hyperliquid-docs/trading/liquidations)
- **Execution costs** use the recorded fills and the snapshot rates of 0.00045 for exchange fees and 0.0005 for builder fees. The prices already incorporate the backtest's execution adjustments. The original backtest checks margin at fill time. These filled trades supply no evidence of a rejection at order placement.

The arithmetic checks reproduced the first trade funding, gross PnL, forfeited margin, net PnL and both liquidation prices from the archived data. The three full snapshots also reconcile to their respective ending equity using all closed trades, fees, funding and open PnL. The vectors cover only the first trade of each run.

## Keeper replay

A simulation starts with the total USDC allocation of the loaded deployments unless the venue was given an explicit balance. A standalone venue uses `with_isolated_margin` to set the balance. Without a balance it can still match orders for the execution tests. Each market starts at 1x and uses its maximum leverage as a single maintenance tier until a historical table is supplied with `set_margin_tiers`. Each row gives the lower notional bound and maximum leverage. The first row starts at zero. The tier at the liquidation price determines the maintenance requirement, including the deduction for the preceding tiers. [Margining](https://hyperliquid.gitbook.io/hyperliquid-docs/trading/margining) [Margin tiers](https://hyperliquid.gitbook.io/hyperliquid-docs/trading/margin-tiers)

The book reserves each opening limit's size times limit price divided by leverage. An immediately executable sell must also cover the higher execution price. A cancellation removes that reservation. A partial fill leaves only the remainder reserved. A change checks the difference before replacing the order. A position takes its entry notional divided by leverage from cash. Entry fees and funding change its collateral. Partial reductions release the corresponding initial margin and gross profit while the remaining position carries the fees and funding. A full close returns the remaining collateral and net proceeds.

A `funding-rate` input supplies a market, settlement time, oracle price and hourly rate. The venue emits a signed funding payment once per market and time, with no payment when flat. A previously settled `funding` input supplies the amount directly. If it arrives after the position has closed, it changes outside cash once. Both inputs must name a market of the receiving deployment. The strategy sees the same funding event in either case. Inputs run in file order. The caller supplies the settlement price and time, so Keeper does not infer an oracle price from a candle or move payments between hours. A debit can trigger liquidation at the last mark before an order prompted by the payment goes out. [Funding](https://hyperliquid.gitbook.io/hyperliquid-docs/trading/funding)

A quote tests the mark directly. With only candles, the open tests for a gap first. The adverse extreme then tests the position held at the open. After a limit fills inside the bar, only the close tests the changed position before another order can match. The extremes may have preceded the fill. An active stop can intervene first if equity at its trigger exceeds maintenance. A stop armed by the fill can execute at the close. A tie goes to liquidation. For a crossing inside the bar the venue uses the threshold, and for a gap it uses the open. A liquidation prevents further matches in that bar. The exit rounds against the position to the market tick. When equity at a tick exactly equals maintenance, that tick is the threshold even if the inverse calculation differs by a rounding error. [Tick and lot size](https://hyperliquid.gitbook.io/hyperliquid-docs/for-developers/api/tick-and-lot-size)

The settlement records gross PnL and forfeited margin separately, with no closing fee. The ledger subtracts forfeited margin once. Even a gap through bankruptcy leaves outside cash intact. The venue cancels active reductions in that market, including stops. An unfilled parent's dormant stop follows its parent. The engine pauses the affected deployment for a position mismatch and withdraws its opening orders. The account can trade again with its remaining cash, but an existing strategy needs an explicit resumption that accepts changed positions. A liquidation is a ledger event with no strategy order or fill.

## Comparison notes

- The test crosses resting limits at the archived entry prices. The normal exit in C uses an immediate fill at the recorded price. It supplies the archived fee rates and uses `with_exact_fees`. Ordinary simulations round fees to six fractional places and the defaults exclude builder fees.
- For C, the estimated threshold is `126067.43029407746502057613` at 20 places. The archived estimate ends in `617` because intermediate divisions round to 20 places. Keeper retains the full decimal precision. Both give the same price at the exchange tick. The actual exit price, size, fees, funding, net PnL and remaining cash agree exactly.
- The separate ADA placement test starts with `89.431237` USDC at 3x. Each buy of `1054` at `0.11453` reserves `120.71462 / 3`. The first displayed balance is `49.193030` in Keeper and `49.193031` in the exchange observation. Keeper uses the quoted initial balance and rounds only the display. The second balance is `8.954824` in both. The third and fourth orders are rejected at placement with `perpMarginRejected` and the message “Insufficient margin to place order.” [Order errors](https://hyperliquid.gitbook.io/hyperliquid-docs/for-developers/api/error-responses)
- An archived run may open a new trade after liquidation. Keeper preserves the cash but pauses the deployment because its strategy interface has no liquidation event and the strategy could still believe it holds the old position.
