# Disposable AKS POC infrastructure

`main.bicep` targets the existing `rg-playground` resource group; it does not
create a subscription-scoped resource or a role assignment. It provisions:

- one Linux `Standard_D2s_v5` AKS system node in `eastus2`;
- AKS OIDC issuer and Workload Identity;
- Azure CNI Overlay with Cilium network policy; and
- one Basic Azure Container Registry.

## Deliberate POC exception: ACR admin credentials

The deployment identity has Resource Group Contributor but cannot create the
`AcrPull` role assignment required by kubelet managed identity. Therefore ACR
admin is enabled **for this disposable POC only**. `scripts/deploy-poc.sh`
reads those credentials at deployment time and creates a namespace-scoped
`kubernetes.io/dockerconfigjson` pull secret. The chart references that pull
secret from the trusted controller and private SpinApp resources. It is never
mounted in, exposed as an environment variable to, or logged by a Wasm agent.

Do not copy this pattern to production. Use managed identity plus `AcrPull`,
disable the registry admin account, use private networking, and rotate/delete
this registry when the POC is removed.

## Validation (does not deploy)

```bash
az bicep build --file infra/aks/main.bicep
```

## Deployment assumptions

- Azure CLI is authenticated to the intended subscription.
- The caller has Contributor on existing resource group `rg-playground`.
- `AKS_SSH_PUBLIC_KEY` is an OpenSSH public key.
- The default ACR name `wasmagenthq3babc8a390` remains globally available;
  override `acrName` if needed.

Provisioning is intentionally an explicit action and is not run by validation:

```bash
az deployment group create \
  --resource-group rg-playground \
  --template-file infra/aks/main.bicep \
  --parameters adminSshPublicKey="$AKS_SSH_PUBLIC_KEY"
```
