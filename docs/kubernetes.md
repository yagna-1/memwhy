# Using memwhy in Kubernetes and Docker

memwhy reads `/proc/PID/...` of a process from outside it. A container has to meet two conditions for that:

1. It must **see the process**: share the target's PID namespace.
2. It must be **allowed to read it**: the `SYS_PTRACE` capability, running as root. memwhy never calls ptrace(2); the kernel guards
   `/proc/PID/{maps,mem,pagemap}` with the same check.

Without 1, `memwhy 1` explains memwhy itself (PID 1 of its own namespace). Without 2, memwhy exits with status 4 and says what to add.

## The image

The `Dockerfile` makes a static image of about 3 MB with only `/usr/local/bin/memwhy` in it: no shell. Build it and push it somewhere your cluster
can pull from (the project does not publish one yet):

    docker build -t registry.example.com/tools/memwhy:0.1.0 .
    docker push registry.example.com/tools/memwhy:0.1.0

The image runs as root on purpose: a non-root user loses the capability added with `--cap-add` and is refused on every process but its own
(tested). Only memwhy's own `/proc` reads happen as root.

## Docker

    docker run --rm --pid=container:NAME --cap-add SYS_PTRACE memwhy 1       # one container's main process
    docker run --rm --pid=host --cap-add SYS_PTRACE memwhy nginx             # any process on the host, by name

**AppArmor.** On Ubuntu and Debian hosts, Docker's default AppArmor profile only lets a container read processes confined by the same
profile. A host process is not, so with `--pid=host` memwhy exits with status 4 even though `SYS_PTRACE` is set. Add
`--security-opt apparmor=unconfined` to that command. This was seen on a GitHub Actions runner (Ubuntu 24.04) and matches how the profile works, but
it was not confirmed by reading the profile on that machine. Looking at another container that runs under the same default profile is expected
to work without the option; CI records the result and this text will be updated. Hosts without AppArmor (such as the one used for the examples
above, and Fedora or Rocky with SELinux defaults) need nothing extra. In Kubernetes, containerd and CRI-O apply their own default profile on
AppArmor hosts, so the same limit can apply: set `appArmorProfile: { type: Unconfined }` in the ephemeral container's `securityContext` if memwhy
is refused despite `SYS_PTRACE` (kubectl debug `--custom` can supply it).

These worked in testing against a target running as another user. If you also pass `--cap-drop ALL`, add `--cap-add DAC_READ_SEARCH`, or the files of
a process owned by another user cannot be opened; Docker's default capability set already has `DAC_OVERRIDE`, which does the same.

## kubectl debug (ephemeral containers)

    kubectl debug -it POD -n NAMESPACE \
      --image=registry.example.com/tools/memwhy:0.1.0 \
      --target=CONTAINER \
      --profile=general \
      -c memwhy-1 \
      -- memwhy 1

- `--target=CONTAINER` makes the debug container join that container's process namespace. In it the target's main process is usually PID 1;
  `memwhy NAME` also works. The container runtime has to support targeting. If it does not, the container may start with its own namespace, and
  memwhy explains itself: check that the first line names your program.
- `--profile=general` adds `SYS_PTRACE` to the ephemeral container, which is what memwhy needs. `sysadmin` runs it privileged, which also works but gives
  more than needed. `baseline`, `restricted` and `netadmin` do not add `SYS_PTRACE`, so memwhy is refused (exit 4). `legacy`, the default of old kubectl
  versions, adds nothing either, and current versions deprecate it. Always pass `--profile`.
- `-c memwhy-1`: ephemeral containers cannot be removed or restarted and stay in the pod's spec until it is deleted, so each run needs a new name.
- `--json` gives machine-readable output. It contains the target's command line and paths; read it before sharing it.

Do not use `--copy-to`. It starts a copy of the pod, and the copy's processes are new ones, not the process whose memory you wanted explained.

### Permissions you need

- RBAC: `patch` on the `pods/ephemeralcontainers` subresource, `get` on pods, and `create` on `pods/attach` for `-it`. The default `edit` and `admin` roles do not
  grant `pods/ephemeralcontainers`.
- Pod Security admission applies to ephemeral containers. `SYS_PTRACE` is not on the `baseline` list of allowed capabilities, so a namespace enforcing
  `baseline` or `restricted` rejects the request. Use a namespace at `privileged` level for debugging, or an exemption. Admission webhooks and policy
  engines may need the same.
- Kubernetes 1.25 or newer (ephemeral containers are stable) and kubectl with `--profile` (1.27 or newer).

### Limits

- Another way is to add a sidecar to the pod spec before the problem happens:

      spec:
        shareProcessNamespace: true
        containers:
          - name: memwhy
            image: registry.example.com/tools/memwhy:0.1.0
            command: ["sleep", "infinity"]   # needs an image with a sleep; the scratch image has none
            securityContext:
              capabilities: { add: ["SYS_PTRACE"] }

  That image has no `sleep`, so use a small base image with the binary copied in, or prefer `kubectl debug`.
- To look at a pod's neighbours on a node: `kubectl debug node/NODE -it --image=... --profile=sysadmin -- memwhy PID`. The node profile uses the
  host PID namespace, so PIDs are the node's. `general` does not add `SYS_PTRACE` on a node.
- Memory limit figures come from cgroup v2 files only. Whether the debug container can read the target's cgroup files depends on its cgroup
  namespace; this has not been tested on a real cluster; only the Docker examples above were run.
- A target in a pod using gVisor or Kata has its own kernel; memwhy cannot read it from outside.
