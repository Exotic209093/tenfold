# Standard corpora: tfz vs lz4 / zstd

Public data: the Silesia corpus and enwik8, fetched with `tools/corpora.ps1` (or
`tools/corpora.sh`). Reproduce with `tenfold corpus-bench corpora/silesia` and
`tenfold corpus-bench corpora/enwik8`; this file is that output.

## Machine and caveats

- AMD Ryzen 7 9800X3D (8 cores), 31 GB RAM, Windows 11, release build of the
  `feat/dict-corpora` branch, 2026-12-18.
- Every measurement runs on one thread. Encode is a single pass; decode is the best of
  3 passes; every block is verified after decoding.
- **Timings are noisy**: a long store ingest was running on the same machine during the
  runs. Ratios are exact; treat MB/s as +/-20%, encode speeds of the slow codecs
  (zstd:19, tfz:7/9) especially.
- Blocks are compressed independently (no state shared between blocks), as in the store.
  A block saving under 3% is stored raw, and counted at its raw size.
- zstd is the `zstd` crate (libzstd) with `bulk` per-block compression, lz4 is
  `lz4_flex` block format. tfz levels 7 and 9 are near-identical in ratio.
- Whole-file mode cuts a file into blocks of at most 16 MiB (mozilla: 4 blocks,
  enwik8: 6). Silesia and enwik8 are single-purpose benchmark corpora; they say little
  about game assets.

## Silesia: whole files, blocks up to 16 MiB

### dickens (10.2 MB)

| codec | ratio | enc MB/s | dec MB/s |
| --- | ---: | ---: | ---: |
| lz4 | 1.585 | 483.8 | 4031 |
| zstd:3 | 2.782 | 208.2 | 793 |
| zstd:9 | 3.105 | 37.8 | 907 |
| zstd:19 | 3.576 | 2.3 | 752 |
| tfz:3 | 2.839 | 16.3 | 774 |
| tfz:5 | 3.179 | 3.1 | 917 |
| tfz:7 | 3.390 | 2.0 | 998 |
| tfz:9 | 3.391 | 2.5 | 1111 |

### mozilla (51.2 MB)

| codec | ratio | enc MB/s | dec MB/s |
| --- | ---: | ---: | ---: |
| lz4 | 1.933 | 681.0 | 3573 |
| zstd:3 | 2.807 | 311.2 | 1046 |
| zstd:9 | 3.062 | 63.5 | 1025 |
| zstd:19 | 3.376 | 4.0 | 846 |
| tfz:3 | 2.981 | 8.7 | 986 |
| tfz:5 | 3.021 | 5.3 | 886 |
| tfz:7 | 3.236 | 3.2 | 1058 |
| tfz:9 | 3.238 | 3.1 | 947 |

### mr (10.0 MB)

| codec | ratio | enc MB/s | dec MB/s |
| --- | ---: | ---: | ---: |
| lz4 | 1.826 | 851.5 | 3879 |
| zstd:3 | 2.811 | 275.9 | 1103 |
| zstd:9 | 3.006 | 54.7 | 987 |
| zstd:19 | 3.209 | 6.5 | 1706 |
| tfz:3 | 3.322 | 30.0 | 1529 |
| tfz:5 | 3.364 | 17.2 | 1613 |
| tfz:7 | 3.503 | 5.9 | 1714 |
| tfz:9 | 3.517 | 2.5 | 1176 |

### nci (33.6 MB)

| codec | ratio | enc MB/s | dec MB/s |
| --- | ---: | ---: | ---: |
| lz4 | 6.064 | 1170.6 | 4528 |
| zstd:3 | 11.837 | 828.8 | 2209 |
| zstd:9 | 14.908 | 135.5 | 2999 |
| zstd:19 | 19.891 | 2.8 | 3443 |
| tfz:3 | 13.637 | 85.1 | 2857 |
| tfz:5 | 15.945 | 11.4 | 4223 |
| tfz:7 | 19.609 | 4.2 | 3819 |
| tfz:9 | 19.792 | 3.1 | 5283 |

### ooffice (6.2 MB)

| codec | ratio | enc MB/s | dec MB/s |
| --- | ---: | ---: | ---: |
| lz4 | 1.410 | 704.5 | 3503 |
| zstd:3 | 1.968 | 217.5 | 952 |
| zstd:9 | 2.155 | 53.7 | 818 |
| zstd:19 | 2.371 | 3.8 | 831 |
| tfz:3 | 2.065 | 14.4 | 849 |
| tfz:5 | 2.099 | 7.5 | 843 |
| tfz:7 | 2.222 | 2.7 | 1051 |
| tfz:9 | 2.222 | 2.5 | 836 |

### osdb (10.1 MB)

| codec | ratio | enc MB/s | dec MB/s |
| --- | ---: | ---: | ---: |
| lz4 | 1.910 | 907.0 | 3586 |
| zstd:3 | 2.880 | 335.9 | 1777 |
| zstd:9 | 3.017 | 76.9 | 2214 |
| zstd:19 | 3.253 | 3.4 | 1241 |
| tfz:3 | 2.892 | 7.2 | 885 |
| tfz:5 | 3.191 | 4.7 | 1370 |
| tfz:7 | 3.254 | 2.5 | 1350 |
| tfz:9 | 3.254 | 2.5 | 1455 |

### reymont (6.6 MB)

| codec | ratio | enc MB/s | dec MB/s |
| --- | ---: | ---: | ---: |
| lz4 | 2.082 | 471.1 | 3869 |
| zstd:3 | 3.420 | 278.8 | 1137 |
| zstd:9 | 3.967 | 55.4 | 1208 |
| zstd:19 | 4.915 | 3.3 | 1422 |
| tfz:3 | 3.527 | 42.3 | 1312 |
| tfz:5 | 4.182 | 6.5 | 1968 |
| tfz:7 | 4.592 | 2.9 | 1339 |
| tfz:9 | 4.593 | 2.4 | 1335 |

### samba (21.6 MB)

| codec | ratio | enc MB/s | dec MB/s |
| --- | ---: | ---: | ---: |
| lz4 | 2.799 | 833.5 | 3946 |
| zstd:3 | 4.357 | 461.7 | 1482 |
| zstd:9 | 4.941 | 96.0 | 1748 |
| zstd:19 | 5.456 | 4.5 | 1685 |
| tfz:3 | 4.452 | 20.4 | 1515 |
| tfz:5 | 4.668 | 8.3 | 1557 |
| tfz:7 | 5.021 | 4.3 | 2285 |
| tfz:9 | 5.028 | 3.5 | 1523 |

### sao (7.3 MB)

| codec | ratio | enc MB/s | dec MB/s |
| --- | ---: | ---: | ---: |
| lz4 | 1.063 | 881.0 | 5295 |
| zstd:3 | 1.312 | 191.9 | 988 |
| zstd:9 | 1.390 | 64.1 | 1067 |
| zstd:19 | 1.450 | 5.8 | 879 |
| tfz:3 | 1.387 | 7.8 | 924 |
| tfz:5 | 1.407 | 7.0 | 1381 |
| tfz:7 | 1.450 | 3.3 | 1362 |
| tfz:9 | 1.450 | 3.4 | 1040 |

### webster (41.5 MB)

| codec | ratio | enc MB/s | dec MB/s |
| --- | ---: | ---: | ---: |
| lz4 | 2.058 | 562.9 | 3570 |
| zstd:3 | 3.424 | 272.4 | 1123 |
| zstd:9 | 4.023 | 57.8 | 1329 |
| zstd:19 | 4.680 | 3.1 | 1640 |
| tfz:3 | 3.713 | 28.3 | 1063 |
| tfz:5 | 4.092 | 5.1 | 1508 |
| tfz:7 | 4.489 | 3.1 | 1798 |
| tfz:9 | 4.494 | 3.0 | 1792 |

### x-ray (8.5 MB)

| codec | ratio | enc MB/s | dec MB/s |
| --- | ---: | ---: | ---: |
| lz4 | 1.000 | 1621.7 | 28051 |
| zstd:3 | 1.393 | 188.3 | 769 |
| zstd:9 | 1.581 | 65.1 | 818 |
| zstd:19 | 1.652 | 6.4 | 545 |
| tfz:3 | 1.901 | 34.2 | 1395 |
| tfz:5 | 1.918 | 10.7 | 1061 |
| tfz:7 | 1.964 | 4.5 | 1127 |
| tfz:9 | 1.966 | 3.7 | 1130 |

### xml (5.3 MB)

| codec | ratio | enc MB/s | dec MB/s |
| --- | ---: | ---: | ---: |
| lz4 | 4.354 | 990.4 | 4256 |
| zstd:3 | 8.414 | 680.6 | 2296 |
| zstd:9 | 10.340 | 123.6 | 2868 |
| zstd:19 | 11.801 | 4.8 | 2894 |
| tfz:3 | 8.254 | 73.2 | 1478 |
| tfz:5 | 8.786 | 14.9 | 2196 |
| tfz:7 | 10.852 | 5.7 | 4085 |
| tfz:9 | 10.866 | 4.3 | 3381 |

### all files (211.9 MB)

Total original bytes / total stored bytes; speeds are total bytes / total time.

| codec | ratio | enc MB/s | dec MB/s |
| --- | ---: | ---: | ---: |
| lz4 | 2.096 | 733.3 | 3988 |
| zstd:3 | 3.203 | 320.2 | 1203 |
| zstd:9 | 3.579 | 68.4 | 1303 |
| zstd:19 | 3.979 | 3.6 | 1220 |
| tfz:3 | 3.478 | 16.3 | 1191 |
| tfz:5 | 3.664 | 6.4 | 1340 |
| tfz:7 | 3.921 | 3.4 | 1534 |
| tfz:9 | 3.926 | 3.0 | 1406 |

## Silesia: 256 KiB blocks

### dickens (10.2 MB)

| codec | ratio | enc MB/s | dec MB/s |
| --- | ---: | ---: | ---: |
| lz4 | 1.574 | 466.7 | 3865 |
| zstd:3 | 2.522 | 214.2 | 997 |
| zstd:9 | 2.769 | 35.7 | 1015 |
| zstd:19 | 2.950 | 5.1 | 965 |
| tfz:3 | 2.611 | 22.9 | 1061 |
| tfz:5 | 2.708 | 9.7 | 1026 |
| tfz:7 | 2.810 | 2.8 | 981 |
| tfz:9 | 2.810 | 2.7 | 1051 |

### mozilla (51.2 MB)

| codec | ratio | enc MB/s | dec MB/s |
| --- | ---: | ---: | ---: |
| lz4 | 1.925 | 714.8 | 3950 |
| zstd:3 | 2.690 | 360.2 | 1200 |
| zstd:9 | 2.828 | 62.9 | 1449 |
| zstd:19 | 3.067 | 5.7 | 919 |
| tfz:3 | 2.828 | 28.8 | 1012 |
| tfz:5 | 2.846 | 13.4 | 966 |
| tfz:7 | 2.927 | 4.1 | 1003 |
| tfz:9 | 2.928 | 3.9 | 1005 |

### mr (10.0 MB)

| codec | ratio | enc MB/s | dec MB/s |
| --- | ---: | ---: | ---: |
| lz4 | 1.816 | 820.0 | 3495 |
| zstd:3 | 2.737 | 261.2 | 972 |
| zstd:9 | 2.841 | 44.8 | 1098 |
| zstd:19 | 2.972 | 8.1 | 957 |
| tfz:3 | 3.375 | 32.4 | 1091 |
| tfz:5 | 3.408 | 15.9 | 1206 |
| tfz:7 | 3.486 | 3.8 | 1119 |
| tfz:9 | 3.499 | 2.8 | 1180 |

### nci (33.6 MB)

| codec | ratio | enc MB/s | dec MB/s |
| --- | ---: | ---: | ---: |
| lz4 | 5.946 | 1390.4 | 5396 |
| zstd:3 | 10.855 | 977.5 | 2924 |
| zstd:9 | 13.078 | 118.6 | 2654 |
| zstd:19 | 15.091 | 3.1 | 2813 |
| tfz:3 | 11.818 | 53.2 | 2270 |
| tfz:5 | 12.223 | 11.6 | 2664 |
| tfz:7 | 14.398 | 4.2 | 3094 |
| tfz:9 | 14.420 | 3.7 | 2498 |

### ooffice (6.2 MB)

| codec | ratio | enc MB/s | dec MB/s |
| --- | ---: | ---: | ---: |
| lz4 | 1.405 | 706.4 | 3418 |
| zstd:3 | 1.939 | 201.1 | 894 |
| zstd:9 | 2.042 | 50.7 | 863 |
| zstd:19 | 2.189 | 6.9 | 869 |
| tfz:3 | 1.993 | 24.1 | 1081 |
| tfz:5 | 2.003 | 14.0 | 906 |
| tfz:7 | 2.077 | 3.3 | 840 |
| tfz:9 | 2.077 | 3.5 | 1178 |

### osdb (10.1 MB)

| codec | ratio | enc MB/s | dec MB/s |
| --- | ---: | ---: | ---: |
| lz4 | 1.875 | 768.0 | 3822 |
| zstd:3 | 2.716 | 309.8 | 1417 |
| zstd:9 | 2.849 | 69.3 | 1626 |
| zstd:19 | 2.862 | 5.9 | 1352 |
| tfz:3 | 2.773 | 26.7 | 1448 |
| tfz:5 | 2.795 | 13.2 | 1282 |
| tfz:7 | 2.833 | 3.8 | 1308 |
| tfz:9 | 2.833 | 3.8 | 1341 |

### reymont (6.6 MB)

| codec | ratio | enc MB/s | dec MB/s |
| --- | ---: | ---: | ---: |
| lz4 | 2.065 | 485.5 | 3129 |
| zstd:3 | 3.227 | 233.2 | 1049 |
| zstd:9 | 3.665 | 35.5 | 1271 |
| zstd:19 | 4.096 | 4.4 | 1118 |
| tfz:3 | 3.339 | 23.6 | 1018 |
| tfz:5 | 3.636 | 8.9 | 1508 |
| tfz:7 | 3.819 | 3.0 | 1057 |
| tfz:9 | 3.819 | 3.0 | 1518 |

### samba (21.6 MB)

| codec | ratio | enc MB/s | dec MB/s |
| --- | ---: | ---: | ---: |
| lz4 | 2.767 | 796.2 | 3786 |
| zstd:3 | 3.962 | 398.8 | 1701 |
| zstd:9 | 4.347 | 81.5 | 2337 |
| zstd:19 | 4.613 | 5.4 | 2254 |
| tfz:3 | 4.103 | 37.4 | 1887 |
| tfz:5 | 4.165 | 14.8 | 1742 |
| tfz:7 | 4.397 | 4.3 | 2021 |
| tfz:9 | 4.401 | 3.6 | 1791 |

### sao (7.3 MB)

| codec | ratio | enc MB/s | dec MB/s |
| --- | ---: | ---: | ---: |
| lz4 | 1.061 | 854.2 | 5579 |
| zstd:3 | 1.327 | 213.0 | 1009 |
| zstd:9 | 1.366 | 47.5 | 1004 |
| zstd:19 | 1.426 | 9.7 | 882 |
| tfz:3 | 1.373 | 24.7 | 1284 |
| tfz:5 | 1.387 | 15.5 | 1114 |
| tfz:7 | 1.411 | 3.7 | 1300 |
| tfz:9 | 1.411 | 3.7 | 811 |

### webster (41.5 MB)

| codec | ratio | enc MB/s | dec MB/s |
| --- | ---: | ---: | ---: |
| lz4 | 2.041 | 566.4 | 4132 |
| zstd:3 | 3.157 | 268.5 | 1149 |
| zstd:9 | 3.583 | 52.4 | 1266 |
| zstd:19 | 3.810 | 5.0 | 1382 |
| tfz:3 | 3.377 | 26.0 | 1054 |
| tfz:5 | 3.492 | 10.3 | 1129 |
| tfz:7 | 3.648 | 3.5 | 1334 |
| tfz:9 | 3.648 | 3.5 | 1309 |

### x-ray (8.5 MB)

| codec | ratio | enc MB/s | dec MB/s |
| --- | ---: | ---: | ---: |
| lz4 | 1.002 | 2039.9 | 59013 |
| zstd:3 | 1.374 | 181.6 | 868 |
| zstd:9 | 1.422 | 68.3 | 811 |
| zstd:19 | 1.552 | 11.0 | 577 |
| tfz:3 | 1.906 | 49.0 | 1088 |
| tfz:5 | 1.934 | 13.0 | 1290 |
| tfz:7 | 1.951 | 3.7 | 1501 |
| tfz:9 | 1.954 | 3.2 | 1131 |

### xml (5.3 MB)

| codec | ratio | enc MB/s | dec MB/s |
| --- | ---: | ---: | ---: |
| lz4 | 4.277 | 988.2 | 3964 |
| zstd:3 | 7.307 | 450.2 | 1528 |
| zstd:9 | 8.784 | 102.7 | 2711 |
| zstd:19 | 9.479 | 3.7 | 3156 |
| tfz:3 | 7.925 | 43.0 | 1843 |
| tfz:5 | 8.353 | 13.0 | 2122 |
| tfz:7 | 8.904 | 4.3 | 2169 |
| tfz:9 | 8.908 | 3.6 | 2508 |

### all files (211.9 MB)

Total original bytes / total stored bytes; speeds are total bytes / total time.

| codec | ratio | enc MB/s | dec MB/s |
| --- | ---: | ---: | ---: |
| lz4 | 2.081 | 747.1 | 4259 |
| zstd:3 | 3.041 | 323.6 | 1291 |
| zstd:9 | 3.278 | 61.5 | 1439 |
| zstd:19 | 3.511 | 5.0 | 1223 |
| tfz:3 | 3.288 | 31.0 | 1244 |
| tfz:5 | 3.351 | 12.2 | 1265 |
| tfz:7 | 3.478 | 3.8 | 1341 |
| tfz:9 | 3.480 | 3.5 | 1309 |


## enwik8: whole files, blocks up to 16 MiB

### enwik8 (100.0 MB)

| codec | ratio | enc MB/s | dec MB/s |
| --- | ---: | ---: | ---: |
| lz4 | 1.745 | 653.5 | 3835 |
| zstd:3 | 2.821 | 313.6 | 1707 |
| zstd:9 | 3.202 | 69.7 | 1770 |
| zstd:19 | 3.640 | 3.2 | 1635 |
| tfz:3 | 2.956 | 21.1 | 1021 |
| tfz:5 | 3.193 | 4.6 | 1270 |
| tfz:7 | 3.489 | 2.7 | 1186 |
| tfz:9 | 3.491 | 2.4 | 1042 |

## enwik8: 256 KiB blocks

### enwik8 (100.0 MB)

| codec | ratio | enc MB/s | dec MB/s |
| --- | ---: | ---: | ---: |
| lz4 | 1.734 | 536.5 | 3754 |
| zstd:3 | 2.636 | 251.2 | 1220 |
| zstd:9 | 2.869 | 44.4 | 1157 |
| zstd:19 | 3.003 | 5.9 | 1076 |
| tfz:3 | 2.729 | 25.0 | 1174 |
| tfz:5 | 2.771 | 12.0 | 1059 |
| tfz:7 | 2.871 | 3.3 | 1248 |
| tfz:9 | 2.872 | 3.3 | 1399 |

