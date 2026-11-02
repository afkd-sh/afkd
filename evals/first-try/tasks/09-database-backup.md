# Nightly database backup that keeps a week

Every night at 01:00, dump my Postgres database `orders` with
`pg_dump orders > /backups/orders-<date>.sql`, using today's date in the file name, and
then delete any dump in /backups that is older than seven days. The dump has been
known to take half an hour on a bad night; give it 45 minutes before giving up.
