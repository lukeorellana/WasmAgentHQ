targetScope = 'resourceGroup'

@description('Azure region for the disposable POC resources.')
param location string = 'eastus2'

@description('Name of the disposable AKS cluster.')
param clusterName string = 'wasmagenthq-poc'

@description('Pinned Kubernetes minor version supported by the Spin shim runtime.')
param kubernetesVersion string = '1.34'

@description('Globally unique Basic ACR name (5-50 lowercase alphanumerics).')
@minLength(5)
@maxLength(50)
param acrName string = 'wasmagenthq3babc8a390'

@description('Linux administrator username for the disposable AKS nodes.')
param adminUsername string = 'azureuser'

@description('SSH public key used only for AKS node administration.')
@secure()
param adminSshPublicKey string

resource registry 'Microsoft.ContainerRegistry/registries@2023-07-01' = {
  name: acrName
  location: location
  sku: {
    name: 'Basic'
  }
  properties: {
    // POC only: Contributor cannot create AcrPull assignments. Deployment creates
    // a namespace-scoped imagePullSecret and never passes these credentials to Wasm.
    adminUserEnabled: true
    publicNetworkAccess: 'Enabled'
  }
}

resource cluster 'Microsoft.ContainerService/managedClusters@2024-10-01' = {
  name: clusterName
  location: location
  sku: {
    name: 'Base'
    tier: 'Free'
  }
  identity: {
    type: 'SystemAssigned'
  }
  properties: {
    dnsPrefix: clusterName
    kubernetesVersion: kubernetesVersion
    enableRBAC: true
    disableLocalAccounts: false

    agentPoolProfiles: [
      {
        name: 'system'
        count: 1
        vmSize: 'Standard_D2s_v5'
        osType: 'Linux'
        osSKU: 'Ubuntu'
        mode: 'System'
        type: 'VirtualMachineScaleSets'
        enableAutoScaling: false
        maxPods: 30
      }
    ]
    linuxProfile: {
      adminUsername: adminUsername
      ssh: {
        publicKeys: [
          {
            keyData: adminSshPublicKey
          }
        ]
      }
    }
    networkProfile: {
      networkPlugin: 'azure'
      networkPluginMode: 'overlay'
      networkPolicy: 'cilium'
      networkDataplane: 'cilium'
      loadBalancerSku: 'standard'
      outboundType: 'loadBalancer'
    }
    oidcIssuerProfile: {
      enabled: true
    }
    securityProfile: {
      workloadIdentity: {
        enabled: true
      }
    }
  }
}

output clusterName string = cluster.name
output clusterResourceId string = cluster.id
output acrName string = registry.name
output acrLoginServer string = registry.properties.loginServer
output acrResourceId string = registry.id
