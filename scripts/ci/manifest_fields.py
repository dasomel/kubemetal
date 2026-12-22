"""Field names of the types the rules descend into, from the Kubernetes API reference (D67).

`field=Type` is descended into, `field=[Type]` is a list of it, a bare name is not looked at.
Names only: this is not a schema, and values are not type-checked here.
"""
from manifest_model import Unsupported

_TOP = "apiVersion kind metadata=ObjectMeta "
_WORKLOAD = _TOP + "status spec="
_TYPES = {
  "Pod": _WORKLOAD + "PodSpec",
  "Deployment": _WORKLOAD + "DeploymentSpec",
  "StatefulSet": _WORKLOAD + "StatefulSetSpec",
  "DaemonSet": _WORKLOAD + "DaemonSetSpec",
  "ReplicaSet": _WORKLOAD + "ReplicaSetSpec",
  "ReplicationController": _WORKLOAD + "ReplicationControllerSpec",
  "Job": _WORKLOAD + "JobSpec",
  "CronJob": _WORKLOAD + "CronJobSpec",
  "Service": _WORKLOAD + "ServiceSpec",
  "PersistentVolumeClaim": _WORKLOAD + "PersistentVolumeClaimSpec",
  "NetworkPolicy": _TOP + "spec=NetworkPolicySpec",
  "Namespace": _TOP + "spec status",
  "Secret": _TOP + "data stringData type immutable",
  "ConfigMap": _TOP + "data binaryData immutable",
  "ServiceAccount": _TOP + "secrets=[ObjectReference] imagePullSecrets=[LocalObjectReference] "
                    "automountServiceAccountToken",
  "EndpointSlice": _TOP + "addressType endpoints=[Endpoint] ports=[EndpointPort]",
  "StorageClass": _TOP + "provisioner parameters reclaimPolicy mountOptions allowVolumeExpansion "
                  "volumeBindingMode allowedTopologies",

  "ObjectMeta": "name generateName namespace selfLink uid resourceVersion generation "
                "creationTimestamp deletionTimestamp deletionGracePeriodSeconds labels "
                "annotations ownerReferences finalizers managedFields",
  "ObjectReference": "apiVersion kind namespace name uid resourceVersion fieldPath",
  "LocalObjectReference": "name",

  "DeploymentSpec": "replicas selector=LabelSelector template=PodTemplateSpec "
                    "strategy=DeploymentStrategy minReadySeconds revisionHistoryLimit paused "
                    "progressDeadlineSeconds",
  "DeploymentStrategy": "type rollingUpdate=RollingUpdateDeployment",
  "RollingUpdateDeployment": "maxSurge maxUnavailable",
  "StatefulSetSpec": "replicas selector=LabelSelector template=PodTemplateSpec "
                     "volumeClaimTemplates=[PersistentVolumeClaim] serviceName "
                     "podManagementPolicy updateStrategy revisionHistoryLimit minReadySeconds "
                     "persistentVolumeClaimRetentionPolicy ordinals",
  "DaemonSetSpec": "selector=LabelSelector template=PodTemplateSpec updateStrategy "
                   "minReadySeconds revisionHistoryLimit",
  "ReplicaSetSpec": "replicas minReadySeconds selector=LabelSelector template=PodTemplateSpec",
  "ReplicationControllerSpec": "replicas minReadySeconds selector template=PodTemplateSpec",
  "JobSpec": "parallelism completions activeDeadlineSeconds podFailurePolicy successPolicy "
             "backoffLimit backoffLimitPerIndex maxFailedIndexes selector=LabelSelector "
             "manualSelector template=PodTemplateSpec ttlSecondsAfterFinished completionMode "
             "suspend podReplacementPolicy managedBy",
  "CronJobSpec": "schedule timeZone startingDeadlineSeconds concurrencyPolicy suspend "
                 "jobTemplate=JobTemplateSpec successfulJobsHistoryLimit failedJobsHistoryLimit",
  "JobTemplateSpec": "metadata=ObjectMeta spec=JobSpec",
  "PodTemplateSpec": "metadata=ObjectMeta spec=PodSpec",

  "PodSpec": "volumes=[Volume] initContainers=[Container] containers=[Container] "
             "ephemeralContainers=[EphemeralContainer] restartPolicy "
             "terminationGracePeriodSeconds activeDeadlineSeconds dnsPolicy nodeSelector "
             "serviceAccountName serviceAccount automountServiceAccountToken nodeName "
             "hostNetwork hostPID hostIPC shareProcessNamespace securityContext "
             "imagePullSecrets=[LocalObjectReference] hostname subdomain affinity schedulerName "
             "tolerations hostAliases priorityClassName priority dnsConfig readinessGates "
             "runtimeClassName enableServiceLinks preemptionPolicy overhead "
             "topologySpreadConstraints setHostnameAsFQDN os hostUsers schedulingGates "
             "resourceClaims resources hostnameOverride workloadRef schedulingGroup",

  "LabelSelector": "matchLabels matchExpressions=[LabelSelectorRequirement]",
  "LabelSelectorRequirement": "key operator values",

  "ServiceSpec": "ports=[ServicePort] selector clusterIP clusterIPs type externalIPs "
                 "sessionAffinity loadBalancerIP loadBalancerSourceRanges externalName "
                 "externalTrafficPolicy healthCheckNodePort publishNotReadyAddresses "
                 "sessionAffinityConfig ipFamilies ipFamilyPolicy allocateLoadBalancerNodePorts "
                 "loadBalancerClass internalTrafficPolicy trafficDistribution",
  "ServicePort": "name protocol appProtocol port targetPort nodePort",
  "PersistentVolumeClaimSpec": "accessModes selector resources volumeName storageClassName "
                               "volumeMode dataSource dataSourceRef volumeAttributesClassName",
  "Endpoint": "addresses conditions hostname targetRef deprecatedTopology nodeName zone hints",
  "EndpointPort": "name protocol port appProtocol",

  "NetworkPolicySpec": "podSelector=LabelSelector ingress=[IngressRule] egress=[EgressRule] "
                       "policyTypes",
  "IngressRule": "from=[NetworkPolicyPeer] ports=[NetworkPolicyPort]",
  "EgressRule": "to=[NetworkPolicyPeer] ports=[NetworkPolicyPort]",
  "NetworkPolicyPeer": "podSelector=LabelSelector namespaceSelector=LabelSelector "
                       "ipBlock=IPBlock",
  "IPBlock": "cidr except",
  "NetworkPolicyPort": "protocol port endPort",
}
_CONTAINER = ("name image command args workingDir ports=[ContainerPort] envFrom=[EnvFromSource] "
              "env=[EnvVar] resources resizePolicy restartPolicy restartPolicyRules "
              "volumeMounts=[VolumeMount] volumeDevices=[VolumeDevice] livenessProbe=Probe "
              "readinessProbe=Probe startupProbe=Probe lifecycle terminationMessagePath "
              "terminationMessagePolicy imagePullPolicy securityContext stdin stdinOnce tty")
_TYPES.update({
  "Container": _CONTAINER,
  "EphemeralContainer": _CONTAINER + " targetContainerName",
  "ContainerPort": "name hostPort containerPort protocol hostIP",
  "EnvVar": "name value valueFrom=EnvVarSource",
  "EnvVarSource": "fieldRef=ObjectFieldSelector resourceFieldRef configMapKeyRef=KeySelector "
                  "secretKeyRef=KeySelector fileKeyRef",
  "ObjectFieldSelector": "apiVersion fieldPath",
  "KeySelector": "name key optional",
  "EnvFromSource": "prefix configMapRef=EnvSource secretRef=EnvSource",
  "EnvSource": "name optional",
  "VolumeMount": "name readOnly recursiveReadOnly mountPath subPath mountPropagation subPathExpr",
  "VolumeDevice": "name devicePath",
  "Probe": "exec=ExecAction httpGet=HTTPGetAction tcpSocket=TCPSocketAction grpc=GRPCAction "
           "initialDelaySeconds timeoutSeconds periodSeconds successThreshold failureThreshold "
           "terminationGracePeriodSeconds",
  "ExecAction": "command",
  "HTTPGetAction": "path port host scheme httpHeaders",
  "TCPSocketAction": "port host",
  "GRPCAction": "port service",
  "Volume": "name hostPath emptyDir gcePersistentDisk awsElasticBlockStore gitRepo "
            "secret=SecretVolume nfs iscsi glusterfs persistentVolumeClaim=ClaimVolume rbd "
            "flexVolume cinder cephfs flocker downwardAPI fc azureFile configMap=ConfigMapVolume "
            "vsphereVolume quobyte azureDisk photonPersistentDisk projected=ProjectedVolume "
            "portworxVolume scaleIO storageos csi=CSIVolume ephemeral image",
  "SecretVolume": "secretName items=[KeyToPath] defaultMode optional",
  "ConfigMapVolume": "name items=[KeyToPath] defaultMode optional",
  "KeyToPath": "key path mode",
  "ClaimVolume": "claimName readOnly",
  "CSIVolume": "driver readOnly fsType volumeAttributes nodePublishSecretRef=LocalObjectReference",
  "ProjectedVolume": "sources=[VolumeProjection] defaultMode",
  "VolumeProjection": "secret=Projection downwardAPI configMap=Projection serviceAccountToken "
                      "clusterTrustBundle podCertificate",
  "Projection": "name items=[KeyToPath] optional",
})
FIELDS = {name: dict((field.split("=") + [None])[:2] for field in spec.split())
          for name, spec in _TYPES.items()}


def check_fields(value, type_name, where=None):
  """Raise on a key the API type does not have; a misspelled field is silently ignored otherwise."""
  where = where or type_name
  if value is None:
    return
  if not isinstance(value, dict):
    raise Unsupported(f"{where} is not a mapping")
  fields = FIELDS[type_name]
  for key, child in value.items():
    if key not in fields:
      raise Unsupported(f"unknown field {where}.{key}")
    nested = fields[key]
    if nested and nested.startswith("["):
      if child is not None and not isinstance(child, list):
        raise Unsupported(f"{where}.{key} is not a list")
      for item in child or []:
        check_fields(item, nested[1:-1], f"{where}.{key}[]")
    elif nested:
      check_fields(child, nested, f"{where}.{key}")
