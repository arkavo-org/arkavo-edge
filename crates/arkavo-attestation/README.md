# arkavo-attestation

Platform attestation and model weights evidence for arkavo-edge agents.

## Platform attestation

- **Platform Evidence Collection**: Securely gathers device identity, platform code, and security state.
- **Security State Detection**: Real-time detection of trusted, suspicious, or compromised system states.
- **Attestation Backends**:
  - macOS: an unsigned platform statement (IOPlatformUUID, serial, model, timestamp) collected via `ioreg` on hosts with a Secure Enclave. The Secure Enclave does not sign it, so it reports neither hardware binding nor freshness.
  - Linux, Windows and other hosts: a software fingerprint only; no TPM 2.0 backend exists.
- **Honest Reporting**: Truthful reporting of platform state to the control plane without local policy enforcement.
- **Cross-platform Support**: Unified attestation interface for macOS, Linux, Windows, and Raspberry Pi.

## Model evidence

Describes *which weights file* a caller points at, so the same weights get the
same key everywhere.

This is a local self-report, not an attestation result. `ModelEvidence` is
unsigned and bound to no key, nonce or device; it does not show which weights a
process has loaded, and its runtime fields are whatever the caller passed in.
Per `docs/swarm-trust-model.md`, self-reports are lower-assurance evidence and
must never be treated as verified or measured-runtime claims. A relying party
has to measure the weights itself, or receive the digest inside a quote signed
by an attested key, before granting anything on it.

- **Content-addressed weights**: `FileModelAttestor` streams a weights file
  through BLAKE3, producing a `blake3:<hex>` digest. Identical weights always
  yield the same digest; a single changed byte changes it.
- **GGUF metadata**: the GGUF v3 header is read (without loading weights) for
  the architecture, logical name, quantization, tensor count and container
  version it declares. Header lengths and counts are untrusted and are checked
  against a 65,535-byte string cap and the file's real length before use.
  `safetensors` files are described by digest alone.
- **Runtime label**: evidence records the inference runtime (`llama.cpp`,
  `mlx`, or another) and an optional engine build identifier, as supplied by
  the caller.
- **SPIFFE/SPIRE naming**: `ModelEvidence::spire_selectors()` returns candidate
  `model:<key>:<value>` selectors and `spiffe_id()` proposes a
  `spiffe://…/model/<arch>/<id>/<digest>` name. Neither issues an identity; a
  SPIRE plugin must measure the workload's weights itself.

```rust
use arkavo_attestation::{FileModelAttestor, ModelAttestor, ModelRuntime};

let evidence = FileModelAttestor::new("model.gguf", ModelRuntime::LlamaCpp)
    .with_runtime_version("llama.cpp-b4567")
    .attest()?;

for selector in evidence.spire_selectors() {
    println!("{selector}");
}
```
