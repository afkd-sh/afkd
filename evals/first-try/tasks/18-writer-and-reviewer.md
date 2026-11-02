# A writer agent and a reviewer agent

Every morning at 09:00, one agent drafts the release notes from the changes in
/home/ola/app/CHANGES since the last tag, into /home/ola/app/NOTES.md. Then a second
agent reviews the draft. If the reviewer isn't happy, the writer gets its comments and
tries again, up to three rounds. The reviewer should not be able to edit the notes
itself, only read them.
