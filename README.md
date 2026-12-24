# CyberSpine

CyberSpine is a tiny asm-like language with a minimal toolchain that let you drive a digital life(e.g. Live2D models, game characters) through a unified and cacheable way.

## Why CyberSpine

One important things to know first is that CyberSpine is not something that aims to be drive faster, it has a very dedicated use that basically let AI drives a body directly.

A unified model can surely reduce the burden for ai to understand basic sdk principles. And we compile the csa to binary executable for a tiny vm, so we can quickly reuse actions compiled before.

Another benefit is self-iterating. AI will get feedback from the vm exexuted result, improve the csa code and recompile. This basically formed a close-loop and let common LLM easily grant the ability to iterate on actions. You can even use a decision one model such as Jev to achieve a quick response in real circumstance, just like how spine and single reflection works.

## Demo

`demos/maze` is the first end-to-end example: a 21×15 grid maze whose path is
marked on the floor (red = turn left, blue = turn right). The action is a `.csa`
program; the body is a Rust `Backend` implementation, and the two only meet
through the rig's muscle and sensor names.

The default run also demonstrates the interrupt boundary. At a junction with no
marker the straight cell is a wall: the runner presses forward for a few ticks
(only `bumps` grows), raises `INTR`, and a linked arbiter backs it off, waits,
then loads a left/right image. The loop is `cyberspine-runtime`'s `Runtime`, the
same one `cyinevm` uses.

The same body ships three ways — linked, as a shared library, and as a process
speaking the wire protocol — and all three draw the same walk from the same rig.
The body, the two boundary packagings and the host are separate crates under
`demos/maze`, and the library path loads a real `cdylib` at run time:

```bash
cargo run -p cyberspine-demo-maze                          # linked, unsigned-junction handover
cargo build -p cyberspine-demo-maze-dylib                  # emits the cdylib
cargo run -p cyberspine-demo-maze -- -b dylib:self         # dynamic library
cargo run -p cyberspine-demo-maze-rpc                      # terminal A
cargo run -p cyberspine-demo-maze -- -b rpc:127.0.0.1:7777 # terminal B
```

See [`demos/maze/README.md`](demos/maze/README.md) for the crate layout, the
unsigned-junction handover, how the viewer reads the body, and what to expect
when it runs.

## Toolchain

The workspace's default members are the two tools, so a release build produces
both:

```bash
cargo build --release
# target/release/cyinea, target/release/cyinevm
```

`cyberspine-asm` builds `cyinea`; `cyberspine-vm` builds `cyinevm`; the loop both
of them share is the library `cyberspine-runtime`.

`cyinea` assembles a `.csa` into a `.csp`; `cyinevm` runs it against a body:

```bash
cyinea -a action.csa
cyinevm -i action.csp --var target=sword --ticks 120 --unpaced --trace > trace.tsv
cyinevm -i idle.csp -i walk.csp --ticks 300   # several images, one session
cyinevm -i action.csp --ticks 120 --unpaced --record run.jsonl  # the run's input tape
cyinevm -i action.csp --replay-run run.jsonl --trace            # the run again, no body
```

A run's tape is the two things only the outside world provides: the sensor reading of every tick
and every applied ruling. `--replay-run` feeds them back into a mock body, so the trajectory can be
reproduced (and observed with `--trace` / `--json` / `--report`) without the body at all. It is an
exact replay: the image must be the one the run was recorded with. See
[`docs/record.md`](docs/record.md).
```

`cyinevm` without `--backend` uses the built-in dummy body and prints a warning.
`-i` may be repeated; the images load in argument order and share one clock and
one body. An `INTR` in a program suspends that instance until the VM answers;
the built-in arbiter is `--on-interrupt stop` (stop it) or `continue`, and
`--interrupt dylib:…|rpc:…` replaces it with a plugin that may rule in several
rounds, load or stop actions, or silence one. `--decisions <path>` records
every ruling and `--replay <path>` re-runs from the record. The maze demo's
default run is a two-round example of the same stream; see
[`docs/interrupt.md`](docs/interrupt.md) §14.
See [`docs/vm.md`](docs/vm.md) for the lifetime, pacing, trace, interrupt
and static-linking rules, and [`docs/interrupt.md`](docs/interrupt.md) for the
interrupt model, the reason templates, and the arbiter boundary.

```bash
cargo install --path crates/cyberspine-asm
cargo install --path crates/cyberspine-vm
```

## Bodies

A body — the thing being driven — is a Rust `Backend` implementation, and it can
be packaged three ways:

- **linked**: depend on the body's crate and hand it to `Runtime::start`; for
  `cyinevm` this is the `LinkedBody` type compiled into the binary.
- **dynamic library**: build the body as a `cdylib` and load it at run time.
- **RPC**: run the body in its own process and connect over TCP.

The two boundary-crossing packagings share one wire protocol, and a body written
for one is one `export!` away from the other; a linked body is a direct call.
See [`docs/backend.md`](docs/backend.md); `cyinevm` runs an image against any of
them, and `demos/maze` is one body written all three ways:

```bash
cyinevm -i action.csp -b rpc:127.0.0.1:7777
cyinevm -i action.csp -b dylib:bodies/robot.dll
```

## License

Licensed under either of

- Apache License, Version 2.0 ([LICENSE-APACHE](LICENSE-APACHE))
- MIT license ([LICENSE-MIT](LICENSE-MIT))

at your option.

Unless you explicitly state otherwise, any contribution intentionally submitted
for inclusion in the work by you, as defined in the Apache-2.0 license, shall be
dual licensed as above, without any additional terms or conditions.
