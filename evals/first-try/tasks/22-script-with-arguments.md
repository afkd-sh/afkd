# A script I run with arguments

Not a background job: I want a small afkd script I run from the terminal now and then,
giving it a folder name and a width, as in `photos 800`. It runs
`mogrify -resize <width> <folder>/*.jpg`. If I forget the arguments, it should say how
to call it and fail.
