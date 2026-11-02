# Check disk space during working hours

At the top of every hour, but only between 08:00 and 18:00 on weekdays, run
`/usr/local/bin/check-disk --warn 85` on this machine. It's a quick command; if it hangs
for more than a minute something is wrong, so stop it and count the run as failed.
