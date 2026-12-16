# Security

memwhy reads the memory of other running processes. Treat it with the care you would give a debugger.

## Reporting a vulnerability

Report privately through GitHub security advisories:
<https://github.com/yagna-1/memwhy/security/advisories/new>. Please do not open a public issue for a vulnerability. Include the version
(`memwhy --version`), the kernel and distribution, and, if you can, a small program that triggers it. I aim to reply within a week.
Until 1.0 only the latest release gets fixes.

## What memwhy does with privileges

- It opens `/proc/PID/{maps,smaps_rollup,pagemap,mem,status,...}` read-only. It does not call ptrace(2), send signals or write to the target.
  It needs the permission that a ptrace attach would need (root, or `CAP_SYS_PTRACE`) because the kernel guards those files that way.
- It also parses ELF files the target has mapped, to find build ids and symbols.
- It is meant to run for a short time, on request. It is not a daemon and opens no network connections.

## Threat model: the target is hostile

The process being read may be controlled by an attacker, and its memory changes while memwhy reads it. memwhy is run, often as root, by someone
who is trying to understand that process.

In scope (please report):

- A panic, crash, hang, unbounded loop or unbounded allocation caused by the bytes of a target process, its `/proc` files, or an ELF file it maps.
- Any write to, signal to, or other change of the target, or a pause of the target that memwhy causes.
- Reading a file the user did not ask about, for example through a path or link that a target controls.
- Terminal escape sequences or control characters from a target's name, command line or paths reaching a terminal unescaped.
- Output that makes an unprivileged-looking value appear privileged, or otherwise misleads the person reading it in a way a target can choose.

Out of scope:

- A hostile target making the numbers wrong. Everything decoded from a target's memory is the target's claim. memwhy labels such findings
  `estimated` or `unknown` and never treats them as proof; the resident total comes from the kernel's page tables. Wrong numbers are bugs, but
  ordinary ones: use the issue template.
- Anything that needs the attacker to already be root on the machine.
- What a process can read of itself.

## For people running it

- Reports contain command lines and paths of the target. Command lines often hold secrets. Read a report before you share it.
- In a container, give it `SYS_PTRACE` and a shared PID namespace, not `--privileged`. See `docs/kubernetes.md`.
- Release archives come with `SHA256SUMS` and a build attestation: `gh attestation verify FILE --repo yagna-1/memwhy`.
