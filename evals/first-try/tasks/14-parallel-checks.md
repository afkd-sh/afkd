# Two checks side by side

Every 30 minutes, run two checks at the same time rather than one after the other:
`./check-api.sh` and `./check-db.sh`, both in /opt/monitor. Each gets at most two
minutes. The run should fail if either check fails, but I always want both to have run.
