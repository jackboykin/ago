# ago

Memory for coding agents that the agent does not write. ago keeps every Claude Code and agy transcript and reads them back with their age attached.

```sh
ago                       # the last sessions in this repository
ago underflow navi48      # search its sessions; -a every repository
ago --kind edit cabac.rs  # slice by kind (user, agent, task, tool, out, edit, compact, note)
ago -t 7d                 # slice by time (30m, 12h, 7d, 2026-12-01, or start..end)
ago @9a47dad0             # outline one; add words to search within it
ago @9a47dad0:412         # read one line whole; :400..440 for a range
ago -r @9a47dad0          # go on with it in its harness, from any machine
ago --tsv -a --kind edit  # tab-separated rows for rg, nu, awk, duckdb, sqlite
```

The transcripts are the only state. Everything else is computed from them, the repository, and the clock.
