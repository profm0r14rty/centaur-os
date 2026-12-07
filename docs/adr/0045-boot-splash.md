# ADR 0045: Boot splash rendered by a host-testable graphics crate

- Status: accepted (Phase B2 implements it)
- Date: 2026-12-01
- Builds on: ADR-0006 (time sources), ADR-0028 (Hoofprint rings),
  ADR-0044 (kernel-owned boot options)

## Context

The boot splash must show only the brand mark on a deep-navy background with a
thin progress line. It must never hide a failure, must cost nothing when it is
off, and must be cheap enough to fit in the boot budget. The framebuffer is
whatever Limine reports; QEMU, real firmware, and future panels may all use a
different channel order.

Two constraints shape the design:

1. The early boot path cannot allocate, sleep, or wait for interrupts. The
   fade therefore reads the TSC between init stages instead of running a timer.
2. Pixel code is easy to get subtly wrong. Keeping it in a `no_std`,
   `forbid(unsafe_code)` crate lets golden images and property tests run on the
   host, while the kernel keeps only the volatile pixel store.

## Decision

1. **One graphics crate, two surfaces.** `crates/centaur-gfx` owns pixel-format
   validation, rectangle/gradient fills, alpha blending, mask downscale and
   integer upscale, and the rounded progress bar. The kernel supplies a
   `Surface` implementation that encodes into Limine's masks and writes with
   `write_volatile`. The host tests use an `Rgb` canvas.
2. **Masks are validated, never assumed.** A `PixelFormat` is built from the
   four mask fields. Missing, overlapping, too-wide, or out-of-word masks are
   rejected; the splash then stays off and the text console remains available.
3. **The scene is a layout plus an overlay.** `scene::render` paints the full
   background once. `scene::render_overlay` repaints only the mark and progress
   rectangles for the fade. Milestones after the fade reaches full opacity
   repaint only the tiny progress rectangle. A test-image-only `splash=hold`
   policy freezes the final step at full opacity and prints `QTEST: splash
   hold`, so a screenshot never races the TSC-driven fade.
4. **The console is suppressed, not disconnected.** While the splash is active
   the framebuffer text sink skips drawing. The logger still formats the record
   once, pushes it into a bounded kernel log ring, and writes it to serial.
   `logcat` reads the ring through `INFO_LOG_RING`.
5. **Handoff is an explicit userland event.** PID 1 calls
   `INFO_SPLASH_DONE` when it reaches the shell or login. The kernel fades out
   for about 150 ms, clears to the console background, resets the console
   parser/cursor, and lets text drawing resume. A second call is a no-op.
6. **Failure paths win.** A panic calls `splash::abort` before printing, which
   drops suppression, clears the mark, and paints a dark red backdrop. A
   `#PF`, `#DF`, early exception, `splash=off`, or `splash=verbose` never waits
   for the splash.
7. **Default policy is build- and firmware-aware.** Auto mode is on when a
   usable framebuffer exists, but off in `checkpoints` builds. The splash
   screenshot cases force a 1024x768 mode; the normal `splash` case passes the
   test-only `splash=hold`, while `splash-panic` keeps `splash=on` because its
   assertion is the red panic backdrop, not the golden frame.

## Consequences

- The splash cannot panic on a bad framebuffer: every geometry, mask, mask
  length, and scale is checked, and the text console is the fallback.
- The measured render cost at 1024x768 under KVM is about 2 ms
  (`QTEST: splash cost_ns=...`), below the 5 ms budget. The fade-out adds its
  intended 150 ms of wall-clock animation at handoff, not drawing cost.
- The kernel log ring is bounded (64 records, 224 bytes each). A very long
  record is truncated with `...`.
- The progress line is a visual milestone indicator, not a percentage of
  boot work. The five milestones are memory, interrupts, drivers, fs mount, and
  userland start.
- The PNG screenshots in the book are generated from the qtest screen dumps;
  they are documentation artifacts, not source assets.
