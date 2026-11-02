# Rebuild the site when a page changes

I write my blog in /home/ana/blog/content. Whenever a Markdown file in there is created
or changed, run `./build.sh` from /home/ana/blog. Editors save in bursts, so wait until
the folder has been quiet for two seconds before building, and ignore the editor's swap
files that end in `.swp`.
