# Keep the dev server running

Start `npm run dev` in /home/ria/web when afkd starts and keep it running. If it dies,
start it again. Every five minutes, check that http://localhost:5173/ answers, and
restart the server if it doesn't. When afkd stops, shut the server down cleanly.
