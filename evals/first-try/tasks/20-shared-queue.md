# Heavy jobs that must not overlap

Two jobs are very heavy on memory: a nightly video transcode at 03:00
(`./transcode.sh` in /srv/media) and an hourly index rebuild (`./reindex.sh` in
/srv/search). They must never run at the same time. If one is running when the other is
due, the second should wait its turn rather than be skipped.
