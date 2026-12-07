package main

// Added to libtailscale by nitya's flake. Turns off tsnet's on-disk network map cache
// before any tailscale_* call: with it, about half of nitya-node's starts on 2026-12-07
// either loaded a cache holding no peers and waited on a map poll that was never
// answered, or hung in tsnet.Up's serve-config reset; with TS_USE_CACHED_NETMAP=false,
// 20 of 20 starts joined within 8 s. Go reads the process environment when the library
// loads, before the Rust code that links it runs, so the knob is set here.

import "os"

func init() {
	if _, set := os.LookupEnv("TS_USE_CACHED_NETMAP"); !set {
		os.Setenv("TS_USE_CACHED_NETMAP", "false")
	}
}
