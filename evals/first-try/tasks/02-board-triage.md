# Triage a board of card files

My team keeps its board as a folder: /home/sam/board has one subfolder per column
(`inbox`, `ready`, `waiting`), and each card is a Markdown file. Every 15 minutes, if
there is anything in `inbox`, have a Claude agent read the cards there and move each
one into `ready` or `waiting`, depending on whether it has enough detail to start on.
The agent should only be allowed to touch files inside the board folder.
