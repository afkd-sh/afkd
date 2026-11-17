# A secret only one step can see

Every hour, run `./fetch.sh` and then `./upload.sh` in /home/raj/sync. The upload needs
the API token from my environment variable `UPLOAD_TOKEN`, passed to it as `API_TOKEN`.
The fetch step should not see the token at all.

env: UPLOAD_TOKEN
