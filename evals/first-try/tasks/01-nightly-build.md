# Nightly build and test

Every night at 02:30, pull the latest changes in my project at /srv/app and run
`make build` followed by `make test`. If the build fails, don't bother running the tests.
I want the run to count as failed when either step fails, so I can spot it in the
dashboard in the morning.
