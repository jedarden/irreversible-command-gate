# Argo Workflow PATH-Wrapper Integration

> **CI host change (2026-12-07):** iad-ci, which ran `icg-ci` and
> `icg-guarded-builder`, is retired (unschedulable since 2026-11-30, hard stop
> 2026-12-08 17:00 CT); nothing should depend on it. CI moves to the Argo
> Workflows `ci` lane on ardenone-cluster (namespace `ci`; shared templates
> vendored under `declarative-config/k8s/ardenone-cluster/ci/`; triggers via
> `argo-events/ci-generic-sensor.yml` and the Forgejo webhook
> `https://webhooks-ardenone-cluster.ardenone.com/ci-push`; read-only status
> `kubectl --server=http://traefik-ardenone-cluster:8001 -n ci get workflows`).
> Per `declarative-config/docs/spot-exit/ci-move-list.md` rows 29 and 35 these
> templates are **NEEDS-PORT on ardenone-cluster**, tracked by
> `declarat-33d4f455`. Until ported, the definitions below still live at the
> iad-ci path, but the `--kubeconfig .../iad-ci.kubeconfig` commands target a
> retired cluster and must not be used; there is no agent write path to the new lane.

This guide explains how to integrate the irreversible-command-gate (icg) PATH-wrapper into Argo Workflow pods to guard CI/CD pipelines against destructive operations.

## Overview

The PATH-wrapper integration extends icg coverage from interactive Claude Code/Codex sessions to Argo Workflow pods, protecting CI/CD pipelines including the icg project's own release pipeline.

## Architecture

### Components

1. **Guarded Builder Image** (`ronaldraygun/argo-guarded-builder:0.1.1`)
   - Extends `ronaldraygun/needle-ci-builder:0.1.5-with-deps`
   - Pre-installs icg binary and PATH-wrapper symlinks
   - Includes the repository rule packs at `/etc/icg/packs`

2. **PATH-Wrapper Mechanism**
   - Symlinks common tools (`git`, `kubectl`, `vault`, `docker`, etc.) to icg binary
   - Intercepts commands before execution
   - Checks against rule packs for allow/deny decisions
   - Passes allowed commands to real binaries

3. **Rule Packs**
   - Define guarded patterns and safe patterns
   - Can be baked into image or mounted at runtime
   - Support repository-specific overrides

## Deployment

### Step 1: Build the Guarded Builder Image

```bash
cd /home/coding/irreversible-command-gate

# Build with pinned version
VERSION=$(cat containers/argo-guarded-builder/VERSION)
docker build \
  --build-arg ICG_VERSION=${VERSION} \
  -f containers/argo-guarded-builder/Dockerfile \
  -t ronaldraygun/argo-guarded-builder:${VERSION} \
  .

# Push to registry
docker push ronaldraygun/argo-guarded-builder:${VERSION}
```

### Step 2: Deploy Workflow Template

The workflow templates are not stored in this repository. They live in
`jedarden/declarative-config` at `k8s/iad-ci/argo-workflows/`
(`icg-ci-workflowtemplate.yml`, `icg-guarded-builder-workflowtemplate.yml`),
and ArgoCD (application `argo-workflows-ns-iad-ci`) syncs them to iad-ci. To
change a template, edit the manifest there, commit, and push; never apply
template YAML against the cluster from this repo — it ships none, and live
edits are reverted by `selfHeal`.

### Step 3: Update Existing Workflows

Modify existing workflow templates to use the guarded image:

```yaml
# Before
image: debian:bookworm

# After
image: ronaldraygun/argo-guarded-builder:0.1.1
```

## Usage

### Running Guarded Workflows

```bash
# Submit a guarded workflow (icg-guarded-builder builds this repo's
# guarded image from its default parameters; icg-ci is the push-triggered
# CI template -- both defined in declarative-config)
kubectl --kubeconfig=/home/coding/.kube/iad-ci.kubeconfig \
  create -f - <<EOF
apiVersion: argoproj.io/v1alpha1
kind: Workflow
metadata:
  generateName: icg-guarded-builder-
  namespace: argo-workflows
spec:
  workflowTemplateRef:
    name: icg-guarded-builder
EOF
```

### Testing Denials

```bash
# In a running workflow pod, test a denied operation
kubectl exec -it <pod-name> -- git push --force
# Expected: command denied: force-push not allowed without prior pull [pack=git, pattern=force-push-without-pull]
```

### Monitoring Coverage

```bash
# Check icg status in a running pod
kubectl exec -it <pod-name> -- icg status

# View denial log
kubectl exec -it <pod-name> -- cat /var/cache/icg/denials.jsonl
```

## Rule Pack Management

### Default Rule Pack

The builder image includes a default rule pack at build time. To update it:

```bash
# Update the pack files in this repository, then rebuild from the repository
# root. The Dockerfile copies packs/ into /etc/icg/packs.
docker build \
  --build-arg ICG_VERSION=0.1.1 \
  -f containers/argo-guarded-builder/Dockerfile \
  -t ronaldraygun/argo-guarded-builder:0.1.1 \
  .
```

### Custom Rule Packs

For project-specific rules, mount a custom ConfigMap:

```yaml
spec:
  templates:
    - name: build-with-custom-rules
      container:
        image: ronaldraygun/argo-guarded-builder:0.1.1
        volumeMounts:
          - name: custom-rules
            mountPath: /etc/icg/packs/runtime.json
            subPath: rule-pack.json
        env:
          - name: ICG_RULE_PACK
            value: /etc/icg/packs/runtime.json
  volumes:
    - name: custom-rules
      configMap:
        name: project-icg-rules
```

### Repository Overrides

For repository-specific exceptions:

```yaml
spec:
  templates:
    - name: build-with-override
      container:
        image: ronaldraygun/argo-guarded-builder:0.1.1
        volumeMounts:
          - name: repo-override
            mountPath: /etc/icg/overrides/repo-name.toml
            subPath: override.toml
  volumes:
    - name: repo-override
      configMap:
        name: repo-icg-override
```

## Self-Referential Protection

The icg project's own release pipeline (`icg-ci`) should use this guarded image:

1. **Update `icg-ci-workflowtemplate.yml`** to use `ronaldraygun/argo-guarded-builder:0.1.1`
2. **Verify the workflow can still build and release icg**
3. **Test that destructive operations in the release workflow are properly denied**

This ensures the guard protecting everything else is itself protected.

## Troubleshooting

### Commands Not Being Intercepted

**Symptoms**: Dangerous commands execute without being checked

**Checks**:
1. Verify symlinks exist: `ls -la /usr/local/bin/ | grep icg`
2. Check PATH order: `echo $PATH` (should have `/usr/local/bin` first)
3. Test wrapper directly: `icg check --command "git push --force"`

**Fix**: Reinstall symlinks or adjust PATH in workflow template

### Rule Pack Not Loading

**Symptoms**: All commands are allowed (fail-open)

**Checks**:
1. Verify rule packs exist: `ls -la /etc/icg/packs/`
2. Test load: `icg coverage --pack /etc/icg/packs`
3. Check permissions: `stat /etc/icg/packs`

**Fix**: Ensure rule pack is mounted or copied into the container

### Release Workflow Updates

**Symptoms**: New icg version not available in workflows

**Steps**:
1. Increment `VERSION` file in `containers/argo-guarded-builder/`
2. Rebuild and push new image from the repository root with the pinned tag.
3. Update workflow templates to reference new tag
4. Test with non-critical workflow first
5. Roll out updates gradually

## Security Considerations

### Rule Pack Integrity

1. **Versioning**: Rule packs should be versioned and tagged in releases
2. **Signing**: Production rule packs should be cryptographically signed
3. **Validation**: Workflow should validate rule pack checksums before use

### Fail-Open Behavior

icg fails-open if the rule pack is missing or corrupted. This is intentional:

- A missing rule pack shouldn't block all CI/CD
- Errors are logged to `/var/cache/icg/denials.jsonl`
- Monitoring should alert on missing rule packs

### Audit Trail

Denied commands are logged with full context:

```json
{
  "timestamp": "2026-08-20T12:34:56Z",
  "id": "denial-abc123",
  "pack_id": "git",
  "pattern_id": "force-push-without-pull",
  "severity": "critical",
  "reason": "force-push not allowed without prior pull",
  "context": {
    "tool": "git",
    "command": "git push --force",
    "user": "argo-workflow",
    "pod": "icg-guarded-abc123"
  }
}
```

Logs are persisted to `/var/cache/icg/denials.jsonl` and can be exported for incident review.

## Rollout Strategy

1. **Phase 1**: Deploy to low-risk workflows (testing, feature branches)
2. **Phase 2**: Deploy to medium-risk workflows (integration, staging)
3. **Phase 3**: Deploy to high-risk workflows (production releases)
4. **Phase 4**: Enable for icg's own release pipeline (self-referential)

## Monitoring

### Scrape and alert integration

Run the standalone monitor beside the guard or under the same supervisor:

```bash
icg monitor --host 0.0.0.0 --port 8080
```

It provides `GET /health/live`, `GET /health/ready`, and `GET /metrics`.
The metrics endpoint combines durable health, rolling deny-rate telemetry,
rule-pack load state, denial-log availability, and denial counts grouped by
pack and pattern. Configure its files with `ICG_HEALTH_PATH`,
`ICG_TELEMETRY_PATH`, `ICG_DENIAL_LOG`, and `ICG_RULE_PACK` when the defaults
do not match the deployment.

The rolling telemetry metrics are descriptive: the window contains up to 1,000
individual evaluations by default, with each denial sampled as `1` and each
other verdict as `0`. Its mean and deny rate are therefore identical, and its
standard deviation is a population value for individual outcomes, not a
confidence interval or a release-level anomaly test. The high-deny-rate alert
is an operational prompt to inspect the durable release evidence; poison-pill
rollback uses the separate per-release baseline shown by `icg telemetry status`.

Operational telemetry commits serialize the complete read-modify-write transaction
across processes. A caller's pending evaluations, rule-counter increments, and
bypass events are applied to the latest stored state before atomic replacement;
loading an older snapshot cannot discard another caller's committed updates.
The evaluation window and bypass history retain their configured bounds.
`icg telemetry configure` preserves retained evaluation timestamps, health,
rule counters, and rollback cooldown state; shrinking the window keeps its most
recently committed evaluations.

Use the checked-in integration assets:

- `monitoring/prometheus/scrape.yml` — scrape job for the monitor.
- `monitoring/prometheus/alerts.yml` — high deny-rate, crash/dead process,
  rule-pack loading, denial-log, and critical-denial alerts.
- `monitoring/grafana/icg-overview.json` — health, deny-rate, crash, pack,
  and top-rule dashboard.
- `monitoring/promtail/config.yml` — structured JSONL denial-log shipping to
  Loki. Mount both `denials.jsonl` and rotated `denials*.jsonl` files.

The hook writes denied operations to `/var/cache/icg/denials.jsonl` (or
`ICG_DENIAL_LOG`). Payloads are redacted by default; set
`ICG_LOG_FULL_CONTENT=true` only when the destination has an approved access
policy. Alert labels use rule metadata rather than command contents.

The default sink is reserved for live traffic: a Rust test process running
against this library is refused it and records nothing, so building or testing
icg on an instrumented host cannot pollute the collection window. Tests that
need recorded denials set `ICG_DENIAL_LOG` to a scratch path, as any deployment
that names its own sink would.

## Related Documentation

- [Main README](../README.md)
- [Operator Training Manual](operators/training-manual.md)
- [Rule Pack Best Practices](developers/rule-pack-best-practices.md)
- [Container README](../containers/argo-guarded-builder/README.md)
