# SIG-396 testnet observations

Grid results came from commit `8e9d51bf83254697b02c3e07b3205c0a0f400b1f`. The grid FINDINGS section numbers below follow `5a87827db9a7b0321b7aff3fb5375352219af2e4`. Sizes and prices are decimal strings. Each case isolates the relevant orders. Arrays of sides or parent types denote separate runs.

- §1, attached, live, partialCancel, crossing and iocPartial cover `resting_pair`, `partial_then_full`, `cancel_partial`, `immediate_fill` and `partial_ioc`, respectively. In `partial_then_full` the stop condition already held at the first fill. The child stayed dormant until the second fill. The §1 summary also reports `cancel_unfilled` for zero run 2. The zero log ends with both orders open, so the cancellation comes from the summary alone.
- §1 and §2, offline and offlineShort cover `flat_then_reopen`. The second stop condition already held when its parent filled. §1 and §3, excess covers `excess_stops` and `reduce_with_limits`.
- §3, closeLegs covers `equal_limits`, `replace_limit`, `overlapping_limits` and `small_limit`. Two overlapping limits can coexist when the newer limit alone cannot close the position.
- §6, backstop covers `layered_stops`. The two residue runs cover `self_trade`, `full_fixed_below_minimum` and `position_below_minimum`. Both 40-unit stops closed the entire position below $10.
- Tiered take-profit FINDINGS, minimum notional at trigger, dust, commit `816fa340d7c7005918e35447a031bd953aee1a7a` covers `partial_fixed_minimum`. The observed order was a fixed-size take-profit for part of a long. A stop-loss test using that threshold adapts the trigger direction.

The grid §7 probe left the exchange order cap untested. Use the two visible orders in `resting_pair` to test the deployment cap. One-minute candle trigger and fill rules require separate simulation tests.
