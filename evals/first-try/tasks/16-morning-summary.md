# A morning summary in my timezone

I live in Tokyo. Every morning at 07:30 my time, have an agent look through the
`*.log` files in /home/yui/jobs/logs from the past day, and write a short list of
anything that failed into /home/yui/jobs/morning.md. The machine runs on UTC, so the
schedule has to follow Tokyo time, not the machine's clock.
