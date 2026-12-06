"""Offline checks. Requires Ruby (Psych) or PyYAML in addition to Python and Bash."""

import base64
from collections import namedtuple
import gzip
import importlib.util
import json
import os
from pathlib import Path
import py_compile
import re
import shutil
import subprocess
import tempfile
import unittest
from unittest.mock import patch

ROOT = Path(__file__).resolve().parent
SCRIPTS = ROOT / "scripts"
SPEC = importlib.util.spec_from_file_location("sys_sampler", SCRIPTS / "sace-sys-sampler.py")
SAMPLER = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(SAMPLER)


def fixture_values():
    values = {
        "region": "us-east-1",
        "secret_prefix": "sace-bench/secrets",
        "results_uri": "s3://fixture-bucket/benchmarks",
        "git_ref": "f" * 40,
        "test_slots": 8,
        "max_runtime_hours": 6,
        "claude_version": "-",
    }
    for name, filename in {
        "mount_script": "mount-nvme.sh",
        "sampler_script": "sace-sys-sampler.py",
        "benchmark_script": "run-benchmark.sh",
    }.items():
        values[name] = base64.b64encode((SCRIPTS / filename).read_bytes()).decode()
    return values


def render(values):
    # The template deliberately uses only Terraform's simple interpolation syntax.
    template = (ROOT / "cloud-init.yaml.tftpl").read_text()
    rendered = re.sub(r"\$\{([a-z_]+)\}", lambda m: str(values[m[1]]), template)
    if "${" in rendered or "%{" in rendered:
        raise ValueError("Unsupported Terraform template syntax")
    return rendered


def parse_yaml(rendered):
    try:
        import yaml
    except ImportError:
        if not shutil.which("ruby"):
            raise RuntimeError("Install Ruby or PyYAML to parse cloud-init YAML") from None
        command = "print JSON.generate(YAML.safe_load(STDIN.read))"
        output = subprocess.check_output(["ruby", "-ryaml", "-rjson", "-e", command],
                                         input=rendered, text=True)
        return json.loads(output)
    return yaml.safe_load(rendered)


def file_contents(config):
    return {
        item["path"]: (
            base64.b64decode(item["content"]).decode()
            if item.get("encoding") == "b64" else item["content"]
        )
        for item in config["write_files"]
    }


class CloudInitTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.values = fixture_values()
        cls.rendered = render(cls.values)
        cls.config = parse_yaml(cls.rendered)
        cls.files = file_contents(cls.config)

    def test_terraform_template_inputs_match(self):
        main = (ROOT / "main.tf").read_text()
        keys = set(re.findall(r"^    ([a-z_]+)\s*=", main.split("base64gzip(templatefile", 1)[1],
                              re.MULTILINE))
        self.assertEqual(keys, self.values.keys())
        terraform = os.environ.get("SACE_IAC_TERRAFORM")
        if terraform:
            with tempfile.TemporaryDirectory() as directory:
                # JSON mappings need an HCL conversion when embedded as expression literals.
                expression = "base64encode(templatefile(" + json.dumps(
                    str(ROOT / "cloud-init.yaml.tftpl")) + ", jsondecode(" + json.dumps(
                        json.dumps(self.values)) + ")))"
                result = subprocess.check_output([terraform, "console"], cwd=directory,
                                                 input=expression + "\n", text=True)
            self.assertEqual(base64.b64decode(json.loads(result)).decode(), self.rendered)

    def test_user_data_fits_ec2_limit_after_compression(self):
        self.assertTrue(self.rendered.startswith("#cloud-config\n"))
        self.assertLessEqual(len(gzip.compress(self.rendered.encode())), 16384)

    def test_bootstrap_only_runs_bootstrap(self):
        self.assertEqual(self.config["runcmd"], [["/usr/local/libexec/sace-bench/bootstrap"]])
        bootstrap = self.files["/usr/local/libexec/sace-bench/bootstrap"]
        self.assertLess(bootstrap.index("enable --now sace-bench-autoshutdown.timer"),
                        bootstrap.index("apt-get update"))
        self.assertNotIn("get-parameters", bootstrap)
        self.assertNotIn("ab_agent_eval.py", bootstrap)
        self.assertIn("--features hammer", bootstrap)
        self.assertIn("--bin sace-hammer", bootstrap)
        self.assertIn("{sace,sgp,sace-server,sace-hammer}", bootstrap)

    def test_shutdown_stops_runner_exports_and_powers_off(self):
        timer = self.files["/etc/systemd/system/sace-bench-autoshutdown.timer"]
        expiry = self.files["/usr/local/libexec/sace-bench/expire"]
        self.assertIn("OnBootSec=6h", timer)
        self.assertIn("OnCalendar=minutely", timer)
        self.assertLess(expiry.index("stop sace-bench-run.service"), expiry.index("--export-only"))
        self.assertLess(expiry.index("--export-only"), expiry.index("poweroff"))

    def test_distinct_users_and_local_server(self):
        users = {u["name"]: u for u in self.config["users"] if isinstance(u, dict)}
        self.assertEqual(set(users), {"bench-agent", "bench-runner", "bench-server"})
        for user in users.values():
            self.assertTrue(user["lock_passwd"])
            self.assertNotIn("sudo", user)
        service = self.files["/etc/systemd/system/sace-standalone.service"]
        self.assertIn("User=bench-server", service)
        self.assertIn("MemoryMax=infinity", service)
        self.assertIn("--bind 127.0.0.1:8443", service)
        self.assertIn("--test-slots 8", service)
        boundary = self.files["/usr/local/libexec/sace-bench/block-imds"]
        for needle in ("id -u bench-agent", "id -u bench-server", "169.254.169.254"):
            self.assertIn(needle, boundary)
        self.assertIn("bench-runner -m 0700", self.files["/usr/local/libexec/sace-bench/bootstrap"])

    def test_render_without_bucket(self):
        config = parse_yaml(render(dict(self.values, results_uri="", max_runtime_hours=48)))
        files = file_contents(config)
        self.assertIn("RESULTS_URI=''", files["/etc/sace-bench.conf"])
        self.assertIn("OnBootSec=48h", files["/etc/systemd/system/sace-bench-autoshutdown.timer"])

    def test_all_embedded_shell_scripts_parse(self):
        bash_scripts = [content for content in self.files.values() if content.startswith("#!/bin/bash")
                        or content.startswith("#!/usr/bin/env bash")]
        self.assertEqual(len(bash_scripts), 5)
        for content in bash_scripts:
            subprocess.run(["bash", "-n"], input=content, text=True, check=True)


class HostScriptTests(unittest.TestCase):
    def test_script_compilation(self):
        for script in sorted(SCRIPTS.glob("*.sh")):
            subprocess.run(["bash", "-n", str(script)], check=True)
        with tempfile.TemporaryDirectory() as directory:
            py_compile.compile(str(SCRIPTS / "sace-sys-sampler.py"),
                               str(Path(directory) / "sampler.pyc"), doraise=True)

    def test_nvme_guards_precede_formatting(self):
        script = (SCRIPTS / "mount-nvme.sh").read_text()
        for guard in ("mountpoint -q", "Amazon EC2 NVMe Instance Storage", "root_disk", "wipefs",
                      "previously used instance storage", "Using gp3 root"):
            self.assertLess(script.index(guard), script.index("mkfs.ext4"))
        self.assertIn("--level=0", script)
        self.assertIn('UUID=%s', script)

    def test_paid_path_gates_credential_reads(self):
        script = (SCRIPTS / "run-benchmark.sh").read_text()
        fetch = script.index("aws ssm get-parameters")
        for gate in ("umask 077", "preflight.py", '[[ -f "$isolated_driver" ]]',
                     'if "$dry_run"; then', "must be tmpfs"):
            self.assertLess(script.index(gate), fetch)
        self.assertIn("--no-follow-symlinks", script)
        self.assertIn("openssl pkeyutl -sign -rawin", script)


class TerraformBoundaryTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.main = (ROOT / "main.tf").read_text()
        cls.variables = (ROOT / "variables.tf").read_text()

    def test_no_default_inbound_and_on_demand(self):
        for name in ("allowed_ssh_cidrs", "key_name", "use_spot"):
            block = self.variables.split(f'variable "{name}"', 1)[1].split("\n}", 1)[0]
            default = {"allowed_ssh_cidrs": r"\[\]", "key_name": "null", "use_spot": "false"}[name]
            self.assertRegex(block, rf"default\s*=\s*{default}")
        self.assertNotRegex(self.main, r"(?m)^\s*ingress\s*\{")
        self.assertIn("for_each          = var.allowed_ssh_cidrs", self.main)
        self.assertIn('cidrnetmask(cidr) != "0.0.0.0"', self.variables)

    def test_root_imds_and_terminate(self):
        for assertion in (
            r'http_tokens\s*=\s*"required"', r'http_put_response_hop_limit\s*=\s*1',
            r'http_protocol_ipv6\s*=\s*"disabled"', r'encrypted\s*=\s*true',
            r'throughput\s*=\s*250', r'iops\s*=\s*3000', r'delete_on_termination\s*=\s*true',
            r'instance_initiated_shutdown_behavior\s*=\s*"terminate"',
        ):
            self.assertRegex(self.main, assertion)

    def test_no_provider_secret_values_and_iam_is_scoped(self):
        for path in ROOT.glob("*.tf"):
            self.assertNotRegex(path.read_text(), r'ANTHROPIC_API_KEY|OPENAI_API_KEY|aws_ssm_parameter')
        for needle in ("AmazonSSMManagedInstanceCore", "NotResource = local.ssm_parameters",
                       "kms:ViaService", "kms:EncryptionContext:PARAMETER_ARN", "s3:prefix",
                       'Resource = "${local.results_arn}/${var.results_prefix}/*"'):
            self.assertIn(needle, self.main)

    def test_bucket_private_encrypted_versioned_and_expiring(self):
        for flag in ("block_public_acls", "ignore_public_acls", "block_public_policy",
                     "restrict_public_buckets"):
            self.assertRegex(self.main, rf"{flag}\s*=\s*true")
        for needle in ('"AES256"', '"Enabled"', "noncurrent_version_expiration",
                       "abort_incomplete_multipart_upload"):
            self.assertIn(needle, self.main)
        self.assertNotIn("force_destroy", self.main)


class SamplerTests(unittest.TestCase):
    def test_cpu_ignores_guest_counters_and_reports_idle(self):
        with tempfile.TemporaryDirectory() as directory:
            proc = Path(directory)
            (proc / "stat").write_text("cpu  11 3 2 60 10 4 5 5 9 1\ncpu0 0 0 0 0\n")
            self.assertEqual(SAMPLER.cpu_ticks(proc), (100, 70))
        self.assertEqual(SAMPLER.cpu_utilization((100, 70), (120, 84)), 30)
        self.assertIsNone(SAMPLER.cpu_utilization((100, 70), (100, 70)))
        self.assertEqual(SAMPLER.cpu_utilization((100, 70), (120, 69)), 100)

    def test_rss_only_counts_sace_server_and_tolerates_exit(self):
        with tempfile.TemporaryDirectory() as directory:
            proc = Path(directory)
            pids = proc / "cgroup.procs"
            pids.write_text("10\n11\n12\n")
            for pid, name in ((10, "sace-server"), (12, "rustc")):
                (proc / str(pid)).mkdir()
                (proc / str(pid) / "status").write_text(f"Name:\t{name}\nVmRSS:\t2048 kB\n")
            self.assertEqual(SAMPLER.server_rss(proc, pids), 2.0)
            pids.unlink()
            self.assertEqual(SAMPLER.server_rss(proc, pids), 0.0)

    def test_sample_json_contract(self):
        with tempfile.TemporaryDirectory() as directory:
            proc = Path(directory)
            (proc / "meminfo").write_text("MemTotal: 65536 kB\nMemAvailable: 32768 kB\n")
            usage = namedtuple("DiskUsage", "used")(4 * 1024**2)
            with patch.object(SAMPLER.shutil, "disk_usage", return_value=usage), \
                    patch.object(SAMPLER.os, "getloadavg", return_value=(0.25, 0.0, 0.0)):
                result = SAMPLER.sample(proc, proc, proc / "cgroup.procs", 25.0)
        expected = {"cpu_pct": 25.0, "mem_used_mb": 32.0, "mem_avail_mb": 32.0,
                    "disk_used_mb": 4.0, "load_1m": 0.25, "sace_server_rss_mb": 0.0}
        self.assertRegex(result.pop("ts"), r"T.*\+00:00$")
        self.assertEqual(json.loads(json.dumps(result, allow_nan=False)), expected)


if __name__ == "__main__":
    unittest.main()
