# Dependency updates on a branch of their own

Once a week, on Monday morning, have a Claude agent update the dependencies of the Rust
project at /home/max/engine, run the tests and fix what breaks. It must do this in a
separate git worktree, so my own checkout is never touched. If the tests still fail
after the agent's attempt, give it one more try before giving up.
