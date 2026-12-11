# Contributing

How to build, test and propose a change is in [`CONTRIBUTING.md`](../../CONTRIBUTING.md). CI also
fails, on pull requests and on `main`, when git tracks build output (anything inside a folder
named `target*` or `node_modules`, or an `*.o`, `*.rlib` or `*.rmeta` file) or a file larger
than 5 MB. It names the paths; run `just tracked-files` to run the check and its tests
locally.
