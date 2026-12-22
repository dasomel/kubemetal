#!/usr/bin/env python3
"""Rules of check_manifests.py (D67), each with a passing and a failing set."""

import os
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

import check_manifests
import manifest_yaml

SCRIPT = Path(__file__).with_name("check_manifests.py")


def deploy(name="api", pod="", spec="", container="", labels=None, kind="Deployment"):
  labels = labels or f"{{app: {name}}}"
  container = container or "ports: [{containerPort: 8080, name: http}]"
  return f"""
apiVersion: apps/v1
kind: {kind}
metadata: {{name: {name}}}
spec:
{indent(spec, 2)}
  selector: {{matchLabels: {{app: {name}}}}}
  template:
    metadata: {{labels: {labels}}}
    spec:
{indent(pod, 6)}
      containers:
        - name: main
          image: x
{indent(container, 10)}
"""


def indent(text, width):
  return "\n".join(" " * width + line for line in text.strip("\n").split("\n"))


def service(name="api", spec="selector: {app: api}\nports: [{port: 80, targetPort: 8080}]", ns=""):
  namespace = f", namespace: {ns}" if ns else ""
  return f"""
apiVersion: v1
kind: Service
metadata: {{name: {name}{namespace}}}
spec:
{indent(spec, 2)}
"""


def obj(kind, name, body="", api="v1"):
  return f"apiVersion: {api}\nkind: {kind}\nmetadata: {{name: {name}}}\n{body}\n"


def netpol(name, spec):
  return obj("NetworkPolicy", name, "spec:\n" + indent(spec, 2), "networking.k8s.io/v1")


def claim(mode="ReadWriteOnce", name="data"):
  return obj("PersistentVolumeClaim", name, f"spec: {{accessModes: [{mode}]}}")


class Base(unittest.TestCase):
  def run_check(self, *docs):
    return check_manifests.check([("set.yaml", "\n---\n".join(docs))])

  def clean(self, *docs):
    self.assertEqual(self.run_check(*docs), ([], []))

  def finds(self, rule, *docs):
    findings, errors = self.run_check(*docs)
    self.assertEqual(errors, [])
    self.assertTrue(any(f.startswith(rule + " ") for f in findings), findings)

  def cannot(self, *docs):
    _, errors = self.run_check(*docs)
    self.assertTrue(errors)


class Yaml(unittest.TestCase):
  def load(self, text):
    return manifest_yaml.load_all(text)

  def test_constructs(self):
    text = """
# c
a: "8080"   # trailing
b: 8080
c: ['x', "y#z", {d: null}]
e: |
  line # kept

  more
f: >-
  folded
  text
g:
- - 1
  - yes
-
  h: 'it''s'
i: {}
"""
    self.assertEqual(self.load(text), [{
      "a": "8080", "b": 8080, "c": ["x", "y#z", {"d": None}], "e": "line # kept\n\nmore\n",
      "f": "folded text", "g": [[1, True], {"h": "it's"}], "i": {}}])

  def test_unsupported_constructs_raise(self):
    for text in ("a: &x 1", "a: *x", "a: !!str 1", "<<: {a: 1}", "a: one\n  two", "a: [1,\n 2]",
                 "a: \"open\n  end\"", "a: 1\na: 2", "a:\n\t b: 1", "? a\n: b", "a: {b: 1} c"):
      with self.subTest(text=text), self.assertRaises(manifest_yaml.YamlError):
        self.load(text)


class PlainComments(unittest.TestCase):
  def test_hash_after_space_ends_a_plain_scalar_even_inside_quotes(self):
    self.assertEqual(manifest_yaml.load_all("a: say ' #x'\nb: 'x #y'"),
                     [{"a": "say '", "b": "x #y"}])


class Services(Base):
  def test_matching(self):
    self.clean(deploy(), service())
    self.clean(deploy(), service(spec="selector: {app: api}\nports: [{port: 80, targetPort: http}]"))
    self.clean(deploy(container="workingDir: /"), service())

  def test_selects_nothing(self):
    self.finds("service-selector", deploy(), service(spec="selector: {app: no}\nports: [{port: 8080}]"))

  def test_other_namespace(self):
    self.finds("service-selector", deploy(), service(ns="other"))

  def test_explicit_default_namespace_is_the_missing_one(self):
    self.clean(deploy(), service(ns="default"))

  def test_target_port(self):
    for target in ("9999", "grpc"):
      self.finds("service-target-port", deploy(),
                 service(spec=f"selector: {{app: api}}\nports: [{{port: 80, targetPort: {target}}}]"))

  def test_default_target_port_is_port(self):
    self.finds("service-target-port", deploy(),
               service(spec="selector: {app: api}\nports: [{port: 80}]"))

  def test_named_target_without_declared_ports(self):
    self.finds("service-target-port", deploy(container="workingDir: /"),
               service(spec="selector: {app: api}\nports: [{port: 80, targetPort: http}]"))

  def test_protocol(self):
    self.finds("service-target-port", deploy(),
               service(spec="selector: {app: api}\nports: [{port: 8080, protocol: UDP}]"))

  def test_quoted_numbers(self):
    for port in ('{port: 80, targetPort: "8080"}', '{port: "8080"}'):
      self.finds("port-type", deploy(), service(spec=f"selector: {{app: api}}\nports: [{port}]"))

  def test_sidecar_port(self):
    pod = "initContainers:\n  - {name: p, image: x, restartPolicy: Always, ports: [{containerPort: 9}]}"
    self.clean(deploy(pod=pod), service(spec="selector: {app: api}\nports: [{port: 9}]"))
    once = pod.replace(", restartPolicy: Always", "")
    self.finds("service-target-port", deploy(pod=once),
               service(spec="selector: {app: api}\nports: [{port: 9}]"))

  def test_job_sharing_labels_does_not_need_the_port(self):
    job = obj("Job", "migrate", "spec: {template: {metadata: {labels: {app: api}}, "
              "spec: {containers: [{name: c}]}}}", "batch/v1")
    named = service(spec="selector: {app: api}\nports: [{port: 80, targetPort: http}]")
    self.clean(deploy(), job, named)

  def test_external_name(self):
    self.clean(service(spec="type: ExternalName\nexternalName: host.lima.internal"))
    for name in ("192.168.5.2", "'::1'", "10.0.0.1."):
      self.finds("externalname", service(spec=f"type: ExternalName\nexternalName: {name}"))
    self.finds("externalname", service(spec="type: ExternalName\nexternalName: a.b\nports: [{port: 1}]"))

  def test_selectorless(self):
    svc = service(spec="ports: [{name: a, port: 80}]")
    slice_ = """apiVersion: discovery.k8s.io/v1
kind: EndpointSlice
metadata: {name: s, labels: {kubernetes.io/service-name: api}}
addressType: IPv4
endpoints: [{addresses: [192.0.2.1]}]
ports: [{name: a, port: 8080}]
"""
    self.clean(svc, slice_)
    self.finds("endpointslice", svc)
    self.finds("endpointslice", svc, slice_.replace("service-name: api", "service-name: other"))
    self.finds("endpointslice", svc, slice_.replace("{name: a, port", "{name: b, port"))
    self.finds("endpointslice", svc, slice_.replace("192.0.2.1", "mac.local"))


class Workloads(Base):
  def test_probes(self):
    base = "ports: [{containerPort: 8080, name: http}]\n"
    for probe in ("livenessProbe", "readinessProbe", "startupProbe"):
      self.clean(deploy(container=base + f"{probe}: {{tcpSocket: {{port: http}}}}"))
      for port in ("81", "web", '"8080"'):
        findings, errors = self.run_check(
          deploy(container=base + f"{probe}: {{httpGet: {{port: {port}}}}}"))
        self.assertTrue(findings and not errors, (port, findings, errors))

  def test_probe_port_is_per_container(self):
    pod = "initContainers:\n  - name: p\n    image: x\n    restartPolicy: Always\n    "
    self.finds("probe-port", deploy(pod=pod + "readinessProbe: {tcpSocket: {port: http}}"))

  def test_probe_on_plain_init_container(self):
    pod = "initContainers:\n  - {name: p, image: x, readinessProbe: {exec: {command: [a]}}}"
    self.finds("probe-port", deploy(pod=pod))

  def test_unknown_probe_handler(self):
    self.cannot(deploy(container="readinessProbe: {udp: {port: 1}}"))

  def test_selector(self):
    self.finds("workload-selector", deploy(labels="{app: other}"))
    expr = deploy().replace("{matchLabels: {app: api}}",
                            "{matchExpressions: [{key: app, operator: In, values: [api]}]}")
    self.clean(expr)
    self.finds("workload-selector", expr.replace("operator: In", "operator: NotIn"))
    self.cannot(expr.replace("operator: In", "operator: Gt"))

  def test_secret_and_configmap_references(self):
    secret = obj("Secret", "s", "stringData: {k: v}")
    config = obj("ConfigMap", "c", "data: {k: v}")
    for kind, source, other in (("secret", secret, "Secret"), ("configMap", config, "ConfigMap")):
      env = f"env:\n  - name: A\n    valueFrom: {{{kind}KeyRef: {{name: {source.split('name: ')[1][0]}, key: k}}}}"
      self.clean(deploy(container=env), source)
      self.finds("missing-reference", deploy(container=env))
      self.finds("missing-key", deploy(container=env.replace("key: k", "key: z")), source)
      self.clean(deploy(container=env.replace("key: k", "key: z, optional: true")), source)
      self.clean(deploy(container=env.replace("key: k", "key: k, optional: true")))

  def test_env_from_volumes_and_accounts(self):
    for pod, container in (
      ("", "envFrom: [{secretRef: {name: x}}]"),
      ("", "envFrom: [{configMapRef: {name: x}}]"),
      ("volumes: [{name: v, secret: {secretName: x}}]", ""),
      ("volumes: [{name: v, configMap: {name: x}}]", ""),
      ("volumes: [{name: v, projected: {sources: [{secret: {name: x}}]}}]", ""),
      ("volumes: [{name: v, projected: {sources: [{configMap: {name: x}}]}}]", ""),
      ("volumes: [{name: v, persistentVolumeClaim: {claimName: x}}]", ""),
      ("imagePullSecrets: [{name: x}]", ""),
      ("serviceAccountName: x", ""),
      ("", "volumeMounts: [{name: x, mountPath: /x}]"),
    ):
      with self.subTest(pod=pod, container=container):
        self.finds("missing-reference", deploy(pod=pod, container=container))

  def test_cluster_provided_and_optional(self):
    self.clean(deploy(pod="serviceAccountName: default\nvolumes:\n"
                          "  - {name: v, configMap: {name: kube-root-ca.crt}}\n"
                          "  - {name: w, secret: {secretName: x, optional: true}}\n"
                          "  - {name: e, emptyDir: {}}"))

  def test_volume_items_key(self):
    pod = "volumes: [{name: v, secret: {secretName: s, items: [{key: z, path: z}]}}]"
    self.finds("missing-key", deploy(pod=pod), obj("Secret", "s", "data: {k: dg==}"))

  def test_reference_in_other_namespace(self):
    secret = "apiVersion: v1\nkind: Secret\nmetadata: {name: x, namespace: other}\n"
    self.finds("missing-reference", deploy(container="envFrom: [{secretRef: {name: x}}]"), secret)

  def test_unknown_sources(self):
    self.cannot(deploy(pod="volumes: [{name: v, magic: {}}]"))
    self.cannot(deploy(container="envFrom: [{fooRef: {name: x}}]"))
    self.cannot(deploy(container="env: [{name: a, valueFrom: {fooRef: {}}}]"))

  def test_rwo_rolling_update(self):
    volume = "volumes: [{name: v, persistentVolumeClaim: {claimName: data}}]"
    for spec in ("", "replicas: 1\nstrategy: {type: RollingUpdate}",
                 "strategy: {rollingUpdate: {maxSurge: 1}}",
                 'strategy: {rollingUpdate: {maxSurge: "25%"}}',
                 "replicas: 2\nstrategy: {type: Recreate}"):
      self.finds("rwo-volume", deploy(pod=volume, spec=spec), claim())
    for spec in ("strategy: {type: Recreate}", "replicas: 0",
                 "strategy: {rollingUpdate: {maxSurge: 0, maxUnavailable: 1}}",
                 "strategy: {rollingUpdate: {maxSurge: 0%}}"):
      self.clean(deploy(pod=volume, spec=spec), claim())
    self.clean(deploy(pod=volume), claim("ReadWriteMany"))
    self.clean(deploy(pod=volume, kind="StatefulSet"), claim())
    self.finds("rwo-volume", deploy(pod=volume, kind="StatefulSet", spec="replicas: 2"), claim())

  def test_statefulset_claim_template(self):
    spec = "volumeClaimTemplates: [{metadata: {name: v}, spec: {accessModes: [ReadWriteOnce]}}]"
    mount = "volumeMounts: [{name: v, mountPath: /v}]"
    self.clean(deploy(kind="StatefulSet", spec=spec, container=mount))

  def test_cronjob_and_pod_references(self):
    pod = obj("Pod", "p", "spec: {serviceAccountName: x, containers: [{name: c, image: i}]}")
    self.finds("missing-reference", pod)
    cron = obj("CronJob", "j", "spec: {jobTemplate: {spec: {template: {spec: "
               "{serviceAccountName: x, containers: [{name: c}]}}}}}", "batch/v1")
    self.finds("missing-reference", cron)


class Policies(Base):
  client = deploy("web", container="env: [{name: U, value: 'http://api:80/x'}]")
  dns = ("- to: [{namespaceSelector: {matchLabels: {kubernetes.io/metadata.name: kube-system}}, "
         "podSelector: {matchLabels: {k8s-app: kube-dns}}}]\n  ports: [{protocol: UDP, port: 53}]")

  def ingress(self, source="web", port="8080"):
    return netpol("in", "podSelector: {matchLabels: {app: api}}\ningress:\n"
                  f"- from: [{{podSelector: {{matchLabels: {{app: {source}}}}}}}]\n"
                  f"  ports: [{{port: {port}}}]")

  def egress(self, rules):
    return netpol("out", "podSelector: {matchLabels: {app: web}}\npolicyTypes: [Egress]\n"
                  "egress:\n" + rules)

  def allow(self, port="8080", app="api"):
    return (f"- to: [{{podSelector: {{matchLabels: {{app: {app}}}}}}}]\n"
            f"  ports: [{{port: {port}}}]")

  def test_both_sides_allowed(self):
    self.clean(self.client, deploy(), service(), self.ingress(),
               self.egress(self.dns + "\n" + self.allow()))
    self.clean(self.client, deploy(), service(), self.ingress(port="http"),
               self.egress(self.dns + "\n" + self.allow("http")))

  def test_ingress_blocked(self):
    self.finds("netpol-ingress", self.client, deploy(), service(), self.ingress(source="nobody"))
    self.finds("netpol-ingress", self.client, deploy(), service(),
               netpol("deny", "podSelector: {}\npolicyTypes: [Ingress]"))

  def test_egress_blocked(self):
    self.finds("netpol-egress", self.client, deploy(), service(), self.egress(self.dns))
    # The policy sees the pod's port, not the Service's.
    self.finds("netpol-egress", self.client, deploy(), service(),
               self.egress(self.dns + "\n" + self.allow("80")))

  def test_dns_blocked(self):
    self.finds("netpol-dns", self.client, deploy(), service(), self.egress(self.allow()))

  def test_url_forms(self):
    for host in ("api.default", "api.default.svc", "api.default.svc.cluster.local"):
      client = deploy("web", container=f"args: ['--to=http://{host}:80']")
      self.finds("netpol-ingress", client, deploy(), service(), self.ingress(source="nobody"))
    bare = deploy("web", container="env: [{name: A, value: 'api:80'}]")
    self.finds("netpol-ingress", bare, deploy(), service(), self.ingress(source="nobody"))
    config = deploy("web", container="envFrom: [{configMapRef: {name: c}}]")
    self.finds("netpol-ingress", config, deploy(), service(), self.ingress(source="nobody"),
               obj("ConfigMap", "c", "data: {U: 'http://api:80'}"))

  def test_url_to_missing_service_or_port(self):
    self.finds("url-service", self.client)
    self.finds("url-port", deploy("web", container="args: ['http://api:81']"), deploy(), service())

  def test_non_cluster_urls(self):
    self.clean(deploy("web", container="args: ['http://127.0.0.1:1', 'https://example.com/a', "
                                       "'s3://web/', 'sqlite:////tmp/x', 'http://localhost:2']"))

  def test_shell_comment_is_not_traffic(self):
    self.clean(deploy("web", container="args:\n  - |\n    # http://gone:1\n    true"))

  def test_egress_to_outside_needs_an_open_rule(self):
    client = deploy("web", container="args: ['https://example.com/a']")
    self.finds("netpol-egress", client, self.egress(self.dns))
    self.finds("netpol-egress", client, self.egress(self.dns + "\n" + self.allow("443")))
    self.clean(client, deploy(), self.egress(
      self.dns + "\n- to: [{ipBlock: {cidr: 0.0.0.0/0}}]\n  ports: [{port: 443}]"))

  def test_url_with_variable_host(self):
    self.cannot(deploy("web", container="args: ['http://${HOST}:80']"))

  def test_selector_and_ports(self):
    self.finds("netpol-selector", deploy(), netpol("p", "podSelector: {matchLabels: {app: no}}"))
    self.clean(deploy(), netpol("p", "podSelector: {}"))
    self.clean(netpol("p", "podSelector: {}"))
    expr = "podSelector: {matchExpressions: [{key: app, operator: Exists}]}"
    self.clean(deploy(), netpol("p", expr))
    self.finds("netpol-selector", deploy(), netpol("p", expr.replace("Exists", "DoesNotExist")))
    for port in ("9999", "nope"):
      self.finds("netpol-port", deploy(), self.ingress(port=port))

  def test_unknown_policy_fields(self):
    self.cannot(netpol("p", "podSelector: {}\ningress: [{form: []}]"))
    self.cannot(netpol("p", "podSelector: {}\ningress: [{from: [{podSelectors: {}}]}]"))

  def test_ip_block_over_pods_is_not_guessed(self):
    rule = "- to: [{ipBlock: {cidr: 10.0.0.0/8}}]\n  ports: [{port: 8080}]"
    self.cannot(self.client, deploy(), service(), self.egress(self.dns + "\n" + rule))


class Shipped(unittest.TestCase):
  def run_shipped(self, path=None):
    env = dict(os.environ, **({"PATH": path} if path else {}))
    return subprocess.run([sys.executable, "-B", str(SCRIPT)], env=env,
                          capture_output=True, text=True)

  def test_shipped_stack_fits_together(self):
    result = self.run_shipped()
    self.assertEqual((result.returncode, result.stdout), (0, ""), result.stderr)

  def test_without_kubectl_the_skip_is_visible(self):
    result = self.run_shipped("/usr/bin:/bin")
    self.assertEqual((result.returncode, result.stdout), (0, ""), result.stderr)
    self.assertIn("NOT CHECKED: no kubectl", result.stderr)

  def test_bridge_rewrite_without_kubectl_is_an_endpointslice(self):
    text = check_manifests.render(["--namespace", "default", "--bridge-host", "192.0.2.10"])
    self.assertIn("kind: EndpointSlice", text)
    self.assertNotIn("type: ExternalName", text)


class Sets(Base):
  def test_list_kinds(self):
    body = "items:\n" + indent("- " + indent(service().strip(), 2).lstrip(), 2)
    self.finds("service-selector", f"apiVersion: v1\nkind: List\n{body}")

  def test_unknown_kind_and_api_version(self):
    self.cannot(obj("Rollout", "r", api="argoproj.io/v1alpha1"))
    self.cannot(obj("Deployment", "d", "spec: {}", "extensions/v1beta1"))
    self.cannot("foo: bar")
    self.cannot("")

  def test_duplicate_object(self):
    self.finds("duplicate", deploy(), deploy())

  def test_malformed_shape_is_not_a_pass(self):
    self.cannot(obj("Service", "s", "spec: [1]"))

  def test_cli(self):
    with tempfile.TemporaryDirectory() as temp:
      one, two = Path(temp) / "a.yaml", Path(temp) / "b.yaml"
      one.write_text(deploy())
      two.write_text(service())

      def run(*args):
        return subprocess.run([sys.executable, "-B", str(SCRIPT), *map(str, args)],
                              capture_output=True, text=True)

      self.assertEqual(run(one, two).returncode, 0)
      result = run(two)
      self.assertEqual(result.returncode, 1)
      self.assertRegex(result.stdout, r"^service-selector Service/api: ")
      two.write_text("a: *b\n")
      self.assertEqual(run(one, two).returncode, 2)
      self.assertEqual(run(Path(temp) / "missing.yaml").returncode, 2)


if __name__ == "__main__":
  unittest.main()
