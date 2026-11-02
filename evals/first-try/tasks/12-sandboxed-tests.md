# Run the tests with no network

Every night, run `cargo test` in /home/jo/parser, but inside a sandbox: the tests should
not be able to reach the network, and should only be able to write inside the project
folder. I want to know if any test secretly depends on the internet.
