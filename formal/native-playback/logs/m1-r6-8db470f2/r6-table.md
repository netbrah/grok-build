| cfg | shape | property | expected | got | generated/distinct/depth |
|---|---|---|---|---|---|
| `LRS_m1FenceHigh` | fenced, high-water | LatchHoldsUntilCut | P | P | 24689/1785/10 |
| `LRS_m1FenceHigh` | fenced, high-water | NoSilentLatchLoss | P | P | 24689/1785/10 |
| `LRS_m1FenceHigh` | fenced, high-water | RawKept | P | P | 24689/1785/10 |
| `LRS_m1FenceHigh` | fenced, high-water | SharePostsOnce | P | P | 24689/1785/10 |
| `LRS_m1FenceHigh` | fenced, high-water | W_NoNewerExitPending | V (witness) | V | 115/38/3 |
| `LRS_m1RegFence` | fork, REGFENCE, high | ForkPutNotLast | P | P | 290310/21515/15 |
| `LRS_m1RegFence` | fork, REGFENCE, high | LatchHoldsUntilCut | P | P | 290310/21515/15 |
| `LRS_m1RegFence` | fork, REGFENCE, high | NoSilentLatchLoss | P | P | 290310/21515/15 |
| `LRS_m1RegFence` | fork, REGFENCE, high | W_NoSupRepostPending | V (witness) | V | 269/114/4 |
| `LRS_m1RegTimeoutFenced` | fork + REGTIMEOUT + EXITBOUND, high | ForkPutNotLast | V (exploratory; the residual stays) | V | 455/179/4 |
| `LRS_m1RegTimeoutFenced` | fork + REGTIMEOUT + EXITBOUND, high | LatchHoldsUntilCut | V (exploratory; the residual stays) | V | 15503/3379/6 |
| `LRS_mut_m1FenceLive` | fenced, live entry | LatchHoldsUntilCut | V | V | 10400/1280/7 |
| `LRS_mut_m1FenceLive` | fenced, live entry | NoSilentLatchLoss | V | V | 4668/752/6 |
| `LRS_mut_m1RegLive` | fork, REGFENCE, live | LatchHoldsUntilCut | V | V | 37656/5509/8 |
| `LRS_mut_m1RegUnfenced` | fork, REGFENCE=FALSE | LatchHoldsUntilCut | V | V | 125488/13218/10 |
| `LRS_mut_m1RegUnfenced` | fork, REGFENCE=FALSE | NoSilentLatchLoss | V | V | 71363/8804/9 |
