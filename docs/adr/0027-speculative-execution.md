# ADR-0027: Speculative-execution mitigations

- **Status:** Accepted
- **Date:** 2026-11-28
- **Deciders:** CentaurOS kernel maintainers

## Context

CentaurOS runs on x86-64 hardware that may be affected by transient-execution
attacks (Spectre, Meltdown, MDS, L1TF, and their variants). The kernel maps the
entire physical direct map and the kernel image into every user address space;
there is no kernel page-table isolation (KPTI) and no microcode policy of its
own. The project must state honestly what it does and does not mitigate.

## Decision

CentaurOS implements the following, and nothing else:

1. **SMEP and SMAP** are enabled when the CPU supports them. They prevent the
   kernel from speculatively *architecturally* fetching or reading user pages,
   which raises the bar for some Spectre gadgets that rely on user-controlled
   memory being dereferenced in ring 0. They are not a Spectre mitigation.
2. **KASLR** randomises the kernel's virtual and physical base. It makes
   blind ROP and some cache-probing attacks harder; it does not stop a
   transient read that can discover the base.
3. **Bounds-checked parsers and usercopy** reduce the number of attacker-
   controlled branches and memory accesses in the kernel. This is general
   hardening, not a speculative-execution control.
4. **No secret-dependent branches in the one reviewed comparison primitive**
   (`centaur-sec`). Capability generations use it. There are no passwords in
   the current system.

The kernel does **not** implement:

- `IBRS`/`IBPB`, `STIBP`, `SSBD`, or the AMD equivalents;
- retpolines or `lfence` speculation barriers around indirect branches;
- cache/TLB flushing on context switch or syscall entry;
- KPTI / shadow page tables;
- `VERW`-based MDS clearing or L1TF PTE inversion;
- branch-history or loop-stream predictor hardening;
- microcode loading; firmware/microcode is whatever the platform provides.

## Consequences

- On a CPU vulnerable to **Meltdown**, a user process can read kernel memory
  despite the U/S bit. CentaurOS does not defend against this. Such CPUs should
  not be used for security-sensitive work.
- **Spectre v1/v2** gadgets in the kernel are not systematically mitigated.
  The parser discipline (copy to kernel memory, validate, then use) reduces
  the attack surface but does not eliminate it.
- **MDS/L1TF** data sampling is not mitigated; a malicious thread scheduled
  after a secret-handling thread may sample buffers.
- The security policy is therefore: CentaurOS assumes a CPU with hardware
  mitigations enabled by firmware (or an environment where cross-process
  transient attacks are out of scope), and the threat model says so explicitly
  in [the non-goals section](../security/threat-model.md#what-centauros-does-not-defend-against).

## Alternatives considered

- **KPTI**: the largest single win against Meltdown, but it requires a
  separate user page table, a trampoline, and PCID handling. It is deferred
  until the address-space code has per-process kernel mappings and a TLB
  shootdown design that can tolerate the extra switches.
- **Compiler retpolines**: Rust/LLVM support exists (`-Z retpoline`), but it
  costs performance on every indirect call and does not cover all gadgets
  (Spectre v1 bounds checks, for example). A future phase can enable it behind
  a build feature once the performance budget is measured.
- **IBRS/STIBP**: these are MSR writes, but choosing them correctly depends on
  microcode enumeration and has a large performance cost. They belong with a
  CPU-mitigation policy that also handles AMD and virtualised environments.

## References

- [Spectre](https://spectreattack.com/spectre.pdf),
  [Meltdown](https://meltdownattack.com/meltdown.pdf)
- [MDS](https://www.intel.com/content/www/us/en/developer/articles/technical/software-security-guidance/technical-documentation/intel-analysis-microarchitectural-data-sampling.html)
- [L1TF](https://www.intel.com/content/www/us/en/developer/articles/technical/software-security-guidance/technical-documentation/intel-analysis-l1-terminal-fault.html)
