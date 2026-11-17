# Deploy when I push

My code host can call a URL when I push to the main branch. Give me an endpoint it can
call, and when it does, run `./deploy.sh` in /srv/site. The deploy can take up to
fifteen minutes; anything longer should be stopped. Only my code host should be able to
trigger it, so keep the URL secret, and read the secret from the environment variable
`DEPLOY_HOOK_SECRET` rather than writing it in the file.

env: DEPLOY_HOOK_SECRET
