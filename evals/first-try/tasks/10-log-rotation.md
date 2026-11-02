# Rotate the app's logs

Once a day, at a quiet time like 04:00, compress yesterday's log files in /var/log/myapp
and remove compressed ones older than 30 days. The commands are
`gzip /var/log/myapp/*.log.1` and
`find /var/log/myapp -name '*.gz' -mtime +30 -delete`. Times are in UTC, whatever the
machine's own timezone is.
