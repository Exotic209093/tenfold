# Trained dictionaries for small blocks

`tenfold dict-bench <path>` trains on one half of the data and measures the other half,
so the dictionary never saw the blocks it is tested on. Silesia files: alternate blocks
of one file train/test (neighbouring blocks are similar, so this is the optimistic
case). ARK: every other file trains/tests (held out by file, but files from the same
folders sit next to each other in the sample).

Same machine and caveats as `corpora.md` (one core, noisy MB/s, ratios exact).
"saved" = size reduction vs no dictionary; "net" also pays the dictionary's own bytes
once for this small test set (the cost shrinks with store size). zstd rows use zstd's
own trainer as a reference; tfz rows use `tenfold_store::dict::train` (basic COVER).
Each tfz block keeps the dictionary only if that makes it smaller ("dict blocks").

## UE4 .uasset game assets (aggregate numbers only)

9,185 files of at most 1 MiB (every 10th), 64 KiB blocks, 1,026 held-out blocks (67 MB).

| codec | dict | ratio | saved | net | dict blocks | enc MB/s | dec MB/s |
| --- | --- | ---: | ---: | ---: | ---: | ---: | ---: |
| tfz:3 | none | 2.843 |  |  |  | 15.8 | 1035 |
| tfz:3 | 32 KiB (trained in 2.3s) | 2.930 | +3.0% | +2.8% | 444/1026 | 12.6 | 1052 |
| tfz:3 | 128 KiB (trained in 2.8s) | 2.972 | +4.3% | +3.8% | 497/1026 | 11.4 | 1155 |
| tfz:7 | none | 2.946 |  |  |  | 5.1 | 1078 |
| tfz:7 | 32 KiB (trained in 2.4s) | 3.039 | +3.1% | +2.9% | 430/1026 | 3.3 | 1114 |
| tfz:7 | 128 KiB (trained in 3.9s) | 3.091 | +4.7% | +4.1% | 490/1026 | 2.5 | 1338 |
| zstd:3 | none | 2.370 |  |  |  | 505.1 | 1581 |
| zstd:3 | 32 KiB (zstd trainer) | 2.431 | +2.5% | +2.4% | 1023/1026 | 257.4 | 1561 |
| zstd:3 | 128 KiB (zstd trainer) | 2.574 | +7.9% | +7.5% | 1024/1026 | 275.8 | 1472 |

# Silesia files, small blocks

## Silesia/xml, 4 KiB blocks (alternate blocks train/test)

saved = size reduction vs no dictionary; net = the same after adding the dictionary's own bytes once (what a store of only this test set would pay; it shrinks with scale).

| codec | dict | ratio | saved | net | dict blocks | enc MB/s | dec MB/s |
| --- | --- | ---: | ---: | ---: | ---: | ---: | ---: |
| tfz:3 | none | 3.142 |  |  |  | 11.8 | 1332 |
| tfz:3 | 16 KiB (trained in 0.1s) | 4.316 | +27.2% | +25.3% | 652/652 | 10.9 | 2042 |
| tfz:3 | 64 KiB (trained in 0.1s) | 4.289 | +26.7% | +19.0% | 638/652 | 8.2 | 2052 |
| tfz:7 | none | 3.220 |  |  |  | 6.2 | 1017 |
| tfz:7 | 16 KiB (trained in 0.1s) | 4.503 | +28.5% | +26.5% | 652/652 | 2.9 | 2119 |
| tfz:7 | 64 KiB (trained in 0.1s) | 4.631 | +30.5% | +22.6% | 645/652 | 1.1 | 2091 |
| zstd:3 | none | 3.992 |  |  |  | 391.7 | 1228 |
| zstd:3 | 16 KiB (zstd trainer) | 4.973 | +19.7% | +17.3% | 652/652 | 467.8 | 1674 |
| zstd:3 | 64 KiB (zstd trainer) | 5.127 | +22.1% | +12.3% | 652/652 | 506.0 | 1628 |

## Silesia/dickens, 4 KiB blocks (alternate blocks train/test)

saved = size reduction vs no dictionary; net = the same after adding the dictionary's own bytes once (what a store of only this test set would pay; it shrinks with scale).

| codec | dict | ratio | saved | net | dict blocks | enc MB/s | dec MB/s |
| --- | --- | ---: | ---: | ---: | ---: | ---: | ---: |
| tfz:3 | none | 1.572 |  |  |  | 10.6 | 776 |
| tfz:3 | 16 KiB (trained in 0.2s) | 1.911 | +17.8% | +17.3% | 1244/1244 | 8.5 | 719 |
| tfz:3 | 64 KiB (trained in 0.3s) | 1.944 | +19.1% | +17.1% | 1244/1244 | 6.6 | 1026 |
| tfz:7 | none | 1.695 |  |  |  | 6.2 | 631 |
| tfz:7 | 16 KiB (trained in 0.2s) | 1.975 | +14.2% | +13.7% | 1244/1244 | 2.9 | 721 |
| tfz:7 | 64 KiB (trained in 0.4s) | 2.032 | +16.6% | +14.4% | 1244/1244 | 1.1 | 1057 |
| zstd:3 | none | 2.003 |  |  |  | 211.2 | 957 |
| zstd:3 | 16 KiB (zstd trainer) | 2.303 | +13.0% | +12.4% | 1244/1244 | 204.2 | 800 |
| zstd:3 | 64 KiB (zstd trainer) | 2.463 | +18.7% | +16.1% | 1244/1244 | 243.3 | 694 |

## Silesia/samba, 4 KiB blocks (alternate blocks train/test)

saved = size reduction vs no dictionary; net = the same after adding the dictionary's own bytes once (what a store of only this test set would pay; it shrinks with scale).

| codec | dict | ratio | saved | net | dict blocks | enc MB/s | dec MB/s |
| --- | --- | ---: | ---: | ---: | ---: | ---: | ---: |
| tfz:3 | none | 2.375 |  |  |  | 12.4 | 1160 |
| tfz:3 | 16 KiB (trained in 0.2s) | 2.708 | +12.3% | +12.0% | 2246/2637 | 10.3 | 1562 |
| tfz:3 | 64 KiB (trained in 0.4s) | 2.678 | +11.3% | +9.9% | 1884/2637 | 6.8 | 1037 |
| tfz:7 | none | 2.416 |  |  |  | 4.7 | 879 |
| tfz:7 | 16 KiB (trained in 0.2s) | 2.785 | +13.2% | +12.9% | 2315/2637 | 3.0 | 1508 |
| tfz:7 | 64 KiB (trained in 0.4s) | 2.770 | +12.8% | +11.3% | 2066/2637 | 1.2 | 1056 |
| zstd:3 | none | 2.875 |  |  |  | 323.0 | 964 |
| zstd:3 | 16 KiB (zstd trainer) | 3.063 | +6.1% | +5.7% | 2527/2637 | 281.3 | 927 |
| zstd:3 | 64 KiB (zstd trainer) | 3.171 | +9.3% | +7.6% | 2537/2637 | 293.0 | 850 |

## Silesia/nci, 4 KiB blocks (alternate blocks train/test)

saved = size reduction vs no dictionary; net = the same after adding the dictionary's own bytes once (what a store of only this test set would pay; it shrinks with scale).

| codec | dict | ratio | saved | net | dict blocks | enc MB/s | dec MB/s |
| --- | --- | ---: | ---: | ---: | ---: | ---: | ---: |
| tfz:3 | none | 4.647 |  |  |  | 17.0 | 1626 |
| tfz:3 | 16 KiB (trained in 0.5s) | 6.284 | +26.0% | +25.6% | 4027/4095 | 13.9 | 3356 |
| tfz:3 | 64 KiB (trained in 0.9s) | 5.762 | +19.3% | +17.5% | 3870/4095 | 7.3 | 2473 |
| tfz:7 | none | 5.007 |  |  |  | 4.1 | 1110 |
| tfz:7 | 16 KiB (trained in 0.7s) | 6.937 | +27.8% | +27.3% | 4075/4095 | 1.5 | 1989 |
| tfz:7 | 64 KiB (trained in 1.1s) | 6.718 | +25.5% | +23.5% | 3977/4095 | 0.6 | 2357 |
| zstd:3 | none | 6.257 |  |  |  | 422.3 | 1038 |
| zstd:3 | 16 KiB (zstd trainer) | 8.933 | +30.0% | +29.3% | 4095/4095 | 552.5 | 1430 |
| zstd:3 | 64 KiB (zstd trainer) | 9.067 | +31.0% | +28.5% | 4095/4095 | 641.7 | 1658 |

## Silesia/ooffice, 4 KiB blocks (alternate blocks train/test)

saved = size reduction vs no dictionary; net = the same after adding the dictionary's own bytes once (what a store of only this test set would pay; it shrinks with scale).

| codec | dict | ratio | saved | net | dict blocks | enc MB/s | dec MB/s |
| --- | --- | ---: | ---: | ---: | ---: | ---: | ---: |
| tfz:3 | none | 1.522 |  |  |  | 8.3 | 587 |
| tfz:3 | 16 KiB (trained in 0.1s) | 1.603 | +5.1% | +4.3% | 648/751 | 6.3 | 555 |
| tfz:3 | 64 KiB (trained in 0.2s) | 1.580 | +3.7% | +0.4% | 519/751 | 5.7 | 647 |
| tfz:7 | none | 1.534 |  |  |  | 6.0 | 651 |
| tfz:7 | 16 KiB (trained in 0.1s) | 1.627 | +5.7% | +4.9% | 662/751 | 3.1 | 546 |
| tfz:7 | 64 KiB (trained in 0.2s) | 1.613 | +4.9% | +1.6% | 569/751 | 1.4 | 574 |
| zstd:3 | none | 1.661 |  |  |  | 186.4 | 812 |
| zstd:3 | 16 KiB (zstd trainer) | 1.706 | +2.6% | +1.7% | 751/751 | 139.9 | 740 |
| zstd:3 | 64 KiB (zstd trainer) | 1.743 | +4.7% | +1.2% | 751/751 | 146.8 | 695 |

## Silesia/xml, 16 KiB blocks (alternate blocks train/test)

saved = size reduction vs no dictionary; net = the same after adding the dictionary's own bytes once (what a store of only this test set would pay; it shrinks with scale).

| codec | dict | ratio | saved | net | dict blocks | enc MB/s | dec MB/s |
| --- | --- | ---: | ---: | ---: | ---: | ---: | ---: |
| tfz:3 | none | 5.124 |  |  |  | 14.2 | 1522 |
| tfz:3 | 16 KiB (trained in 0.1s) | 5.889 | +13.0% | +9.8% | 161/163 | 12.2 | 1635 |
| tfz:3 | 64 KiB (trained in 0.1s) | 5.760 | +11.0% | -1.5% | 150/163 | 11.6 | 1862 |
| tfz:7 | none | 5.338 |  |  |  | 6.2 | 1662 |
| tfz:7 | 16 KiB (trained in 0.1s) | 6.262 | +14.8% | +11.5% | 163/163 | 3.4 | 2075 |
| tfz:7 | 64 KiB (trained in 0.1s) | 6.212 | +14.1% | +1.0% | 162/163 | 2.0 | 1411 |
| zstd:3 | none | 5.530 |  |  |  | 442.8 | 1338 |
| zstd:3 | 16 KiB (zstd trainer) | 6.101 | +9.4% | +6.0% | 163/163 | 427.2 | 1475 |
| zstd:3 | 64 KiB (zstd trainer) | 6.233 | +11.3% | -2.3% | 163/163 | 425.9 | 1395 |

## Silesia/dickens, 16 KiB blocks (alternate blocks train/test)

saved = size reduction vs no dictionary; net = the same after adding the dictionary's own bytes once (what a store of only this test set would pay; it shrinks with scale).

| codec | dict | ratio | saved | net | dict blocks | enc MB/s | dec MB/s |
| --- | --- | ---: | ---: | ---: | ---: | ---: | ---: |
| tfz:3 | none | 2.153 |  |  |  | 11.8 | 1135 |
| tfz:3 | 16 KiB (trained in 0.2s) | 2.357 | +8.6% | +8.0% | 311/311 | 9.8 | 1164 |
| tfz:3 | 64 KiB (trained in 0.4s) | 2.343 | +8.1% | +5.3% | 311/311 | 9.2 | 1034 |
| tfz:7 | none | 2.212 |  |  |  | 5.8 | 822 |
| tfz:7 | 16 KiB (trained in 0.3s) | 2.461 | +10.1% | +9.4% | 311/311 | 3.0 | 1061 |
| tfz:7 | 64 KiB (trained in 0.5s) | 2.493 | +11.3% | +8.4% | 311/311 | 1.9 | 718 |
| zstd:3 | none | 2.221 |  |  |  | 216.1 | 1114 |
| zstd:3 | 16 KiB (zstd trainer) | 2.426 | +8.5% | +7.7% | 311/311 | 214.4 | 747 |
| zstd:3 | 64 KiB (zstd trainer) | 2.541 | +12.6% | +9.7% | 311/311 | 176.4 | 500 |

## Silesia/samba, 16 KiB blocks (alternate blocks train/test)

saved = size reduction vs no dictionary; net = the same after adding the dictionary's own bytes once (what a store of only this test set would pay; it shrinks with scale).

| codec | dict | ratio | saved | net | dict blocks | enc MB/s | dec MB/s |
| --- | --- | ---: | ---: | ---: | ---: | ---: | ---: |
| tfz:3 | none | 3.147 |  |  |  | 12.1 | 1295 |
| tfz:3 | 16 KiB (trained in 0.2s) | 3.427 | +8.2% | +7.7% | 566/659 | 9.6 | 1184 |
| tfz:3 | 64 KiB (trained in 0.5s) | 3.430 | +8.2% | +6.3% | 515/659 | 8.0 | 868 |
| tfz:7 | none | 3.247 |  |  |  | 4.5 | 870 |
| tfz:7 | 16 KiB (trained in 0.4s) | 3.567 | +9.0% | +8.5% | 560/659 | 2.9 | 947 |
| tfz:7 | 64 KiB (trained in 0.6s) | 3.594 | +9.7% | +7.7% | 531/659 | 2.1 | 876 |
| zstd:3 | none | 3.296 |  |  |  | 344.0 | 1141 |
| zstd:3 | 16 KiB (zstd trainer) | 3.427 | +3.8% | +3.3% | 642/659 | 298.5 | 1118 |
| zstd:3 | 64 KiB (zstd trainer) | 3.528 | +6.6% | +4.6% | 648/659 | 301.5 | 973 |

## Silesia/nci, 16 KiB blocks (alternate blocks train/test)

saved = size reduction vs no dictionary; net = the same after adding the dictionary's own bytes once (what a store of only this test set would pay; it shrinks with scale).

| codec | dict | ratio | saved | net | dict blocks | enc MB/s | dec MB/s |
| --- | --- | ---: | ---: | ---: | ---: | ---: | ---: |
| tfz:3 | none | 7.177 |  |  |  | 15.1 | 1205 |
| tfz:3 | 16 KiB (trained in 1.1s) | 8.185 | +12.3% | +11.6% | 1022/1023 | 11.3 | 1533 |
| tfz:3 | 64 KiB (trained in 1.6s) | 7.808 | +8.1% | +5.3% | 999/1023 | 10.4 | 1538 |
| tfz:7 | none | 7.994 |  |  |  | 4.1 | 1406 |
| tfz:7 | 16 KiB (trained in 0.9s) | 9.333 | +14.3% | +13.6% | 1023/1023 | 1.9 | 1568 |
| tfz:7 | 64 KiB (trained in 1.4s) | 8.806 | +9.2% | +6.1% | 1017/1023 | 1.2 | 2135 |
| zstd:3 | none | 8.477 |  |  |  | 665.1 | 2139 |
| zstd:3 | 16 KiB (zstd trainer) | 10.050 | +15.7% | +14.8% | 1023/1023 | 613.6 | 1565 |
| zstd:3 | 64 KiB (zstd trainer) | 10.176 | +16.7% | +13.4% | 1023/1023 | 624.7 | 1560 |

## Silesia/ooffice, 16 KiB blocks (alternate blocks train/test)

saved = size reduction vs no dictionary; net = the same after adding the dictionary's own bytes once (what a store of only this test set would pay; it shrinks with scale).

| codec | dict | ratio | saved | net | dict blocks | enc MB/s | dec MB/s |
| --- | --- | ---: | ---: | ---: | ---: | ---: | ---: |
| tfz:3 | none | 1.786 |  |  |  | 7.4 | 506 |
| tfz:3 | 16 KiB (trained in 0.2s) | 1.866 | +4.3% | +3.3% | 165/187 | 6.5 | 535 |
| tfz:3 | 64 KiB (trained in 0.3s) | 1.855 | +3.7% | -0.1% | 155/187 | 8.1 | 780 |
| tfz:7 | none | 1.812 |  |  |  | 6.4 | 796 |
| tfz:7 | 16 KiB (trained in 0.1s) | 1.906 | +4.9% | +4.0% | 171/187 | 4.5 | 797 |
| tfz:7 | 64 KiB (trained in 0.1s) | 1.907 | +5.0% | +1.1% | 156/187 | 3.1 | 747 |
| zstd:3 | none | 1.791 |  |  |  | 307.5 | 1085 |
| zstd:3 | 16 KiB (zstd trainer) | 1.796 | +0.3% | -0.7% | 187/187 | 206.0 | 1058 |
| zstd:3 | 64 KiB (zstd trainer) | 1.824 | +1.8% | -2.0% | 187/187 | 205.6 | 951 |
