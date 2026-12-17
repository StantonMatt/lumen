
## Historical scrolling comparison

The m3-compare trials used an identical 5 Mbps ceiling, a scrolling code page
at 2560×1440 and 60 Hz, and commit-to-Linux-NVDEC timing. They excluded Mac
presentation and audio. Compare only the matched pairs below. Each row is a
mean over 60-second runs, or 30 seconds on the slow profile.

| Link | Client | Runs | Updates/s | Mbps | Frozen % | p50 ms | p95 ms | p99 ms | VMAF |
|---|---|---:|---:|---:|---:|---:|---:|---:|---:|
| Steady | Moonlight | 1 | 56.467 | 4.025 | 0 | 39.727 | 42.609 | 43.463 | 99.964 |
| Steady | Native | 1 | 56.367 | 2.994 | 0 | 40.065 | 42.846 | 43.802 | 99.975 |
| Starlink | Moonlight | 3 | 55.250 | 3.980 | 1.010 | 40.571 | 46.654 | 50.933 | 99.962 |
| Starlink | Native | 3 | 56.183 | 3.040 | 0.939 | 40.752 | 43.771 | 45.258 | 99.964 |
| Slow | Moonlight | 3 | 47.522 | 2.788 | 6.097 | 44.575 | 195.316 | 428.779 | 87.361 |
| Slow | Native | 3 | 56.256 | 1.947 | 0.903 | 41.308 | 90.856 | 205.211 | 93.552 |

The Moonlight trials used host `553e061`. The native rows are the archived
`neon2` steady and Starlink trials and the `final` slow trial. Starlink cycled
through 20, 8 and 14 Mbps, and slow through 6, 2 and 4 Mbps. Each included
one 80 ms interruption per 15 seconds. Neither injected random loss.
