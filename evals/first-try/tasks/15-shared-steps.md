# Two jobs that share their steps

I have two jobs that do the same three steps on different folders: fetch, build, test,
which are `git pull`, `make` and `make check`. One job runs on /srv/alpha every hour,
the other on /srv/beta every two hours. Write the three steps once and use them from
both jobs, passing the folder in.
