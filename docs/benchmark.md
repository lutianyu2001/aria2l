# Benchmarks

aria2l compared with [Aria2 Next](https://github.com/AnInsomniacy/aria2-next) 3.1.5, with the same options for both. The
times are in seconds: median (range, number of runs). A is a fast server, B a slower one and C the slowest, as described
under [How It Was Measured](#how-it-was-measured).

## 300 Packages

300 packages of Arch Linux, 1.29 GB together.

| Test | aria2l | Aria2 Next |
| --- | --- | --- |
| three public mirrors, HTTPS | **26.47** (21.42 to 27.99, 3) | 32.11 (27.16 to 40.98, 5) |
| 1 Gbit/s, 50 ms | **11.99** (11.74 to 12.29, 3) | 12.38 (12.19 to 13.26, 3) |
| 1 Gbit/s, 50 ms, HTTPS | **12.10** (11.96 to 12.43, 3) | 12.96 (12.74 to 13.10, 3) |
| 1 Gbit/s, 200 ms, HTTPS | **26.79** (18.64 to 31.82, 11) | 27.32 (24.34 to 33.39, 7) |
| A, B and C, in this order | 15.75 (15.46 to 16.08, 3) | 14.73 (14.59 to 14.79, 4) |
| C, B and A, in this order | **16.97** (15.39 to 17.67, 3) | 23.37 (23.08 to 23.81, 3) |
| a server that never answers, then A and B | **17.14** (16.86 to 17.24, 3) | 51.67 (51.27 to 52.14, 3) |
| A and B, 6 connections allowed to each | **16.66** (16.28 to 17.03, 3) | 19.62 (17.59 to 19.75, 3) |
| same machine, to memory | **0.46** (0.43 to 0.54, 5) | 2.44 (1.93 to 2.78, 5) |
| same machine, to an SSD | **0.69** (0.69 to 0.76, 5) | 2.25 (2.17 to 2.87, 5) |

## One File of 1 GB

| Test | aria2l | Aria2 Next |
| --- | --- | --- |
| 1 Gbit/s, 50 ms | **10.19** (10.08 to 10.65, 3) | 10.22 (10.01 to 10.33, 3) |
| 1 Gbit/s, 50 ms, 0.05% of packets lost | 10.13 (9.94 to 10.54, 3) | 9.86 (9.82 to 9.94, 3) |
| A and B | 12.10 (11.93 to 12.17, 3) | 11.62 (11.51 to 11.67, 6) |
| same machine, to memory | **1.39** (1.36 to 1.42, 5) | 3.65 (2.66 to 4.16, 5) |
| same machine, to memory, HTTPS | **1.77** (1.74 to 1.81, 5) | 2.15 (1.64 to 2.66, 5) |

## Memory and Size

| | aria2l | Aria2 Next |
| --- | --- | --- |
| Peak memory, 300 packages | 31 to 66 MiB | 31 to 84 MiB |
| Peak memory, one file | 6 to 15 MiB | 22 to 80 MiB |
| Program, without symbols | 2.35 MB | 19.25 MB |

The memory is the median of each test, the public mirrors left out. aria2l's program is a small one that only downloads;
Aria2 Next's is its Linux release, which also has BitTorrent and more.

## How It Was Measured

- aria2l at commit `433ec0b`, on 2026-12-31, on Linux 6.8 with an AMD Ryzen 9 5950X.
- The servers were nginx 1.31.11 on the same machine, slowed down with `tc`. A gave 600 Mbit/s with a round trip of
  20 ms, B 200 Mbit/s with 80 ms, and C 40 Mbit/s with 200 ms.
- The public mirrors were geo.mirror.pkgbuild.com, mirrors.kernel.org and mirror.rackspace.com.
- Every file was checked against its SHA-256.
- Options for the packages, and for one file from A and B: `max-concurrent-downloads=16`, `split=4`,
  `max-connection-per-server=4`, `min-split-size=8M`.
- Options for one file from one server: `split=16`, `max-connection-per-server=16`, `min-split-size=1M`.
