### Notes

- The Database crash model gained a `KillInOpen` step that kills the process
  inside the recovery open, on a twin of the disk a kill or a cut left before
  any open repaired it, and opens again; the second open must hold exactly the
  rows of a clean open of another copy of the disk, and the WAL directory the
  clean open's files. Two known engine defects of that open are pinned
  narrowly, counted and proven by controls: a WAL segment missing after a kill
  past the tail trim, and a leftover temporary file after a kill early in the
  open. A third pin covers the measuring helper only: a commit refused with
  `uncertain WAL outcome` after three killed commits (not in `full`) drops a
  measuring scenario; any other failed step is a finding. Test-only; no engine
  behaviour changed.
  The model also permits one power-cut route of an already listed checkpoint
  defect: in `full`, `everysecond` and `snapshot`, an open failing with
  "manifest.json is missing but snapshot object" after a power cut that
  follows a killed checkpoint; any other open error, source or disk mode
  stays a finding.
  The crash-injecting VFS gained `refused_call()`, the mutating call a spent
  arming budget killed (the trace ends at the last call served, its
  neighbour); the model judges that call when an open returns `Ok` over a
  dead process.
