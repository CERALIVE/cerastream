#!/usr/bin/env python3
"""Structural gate for the containerized release build.

The sibling shell contracts assert on workflow TEXT. This one parses the YAML,
because the properties that matter here are structural: `container:` has to be
attached to the build job (not merely present somewhere in the file), the image
has to be resolved from a prior job's output rather than a literal, and both
matrix arms have to stay on their native runner. Text matching cannot tell the
difference between any of those and a comment.

Run `--self-test` to prove each assertion actually fails when its property is
removed; CI runs both.
"""

from __future__ import annotations

import copy
import pathlib
import sys

import yaml

REPO_ROOT = pathlib.Path(__file__).resolve().parents[2]
RELEASE_WORKFLOW = REPO_ROOT / ".github" / "workflows" / "publish-release.yml"

SUITE_OUTPUT = "${{ needs.resolve-suite.outputs.suite }}"
CONTAINER_IMAGE = f"debian:{SUITE_OUTPUT}-slim"
GLIBC_FLOOR_OUTPUT = "${{ needs.resolve-suite.outputs.glibc_floor }}"
LIBC_DEPENDS = '--depends "libc6 (>= ${GLIBC_FLOOR})"'
ENGINE_ELF = "build-output/usr/bin/cerastream"
PLUGIN_ELF = "libgstfallbackswitch.so"
GLIBC_GATE = "ci/check-glibc-floor.sh"

EXPECTED_ARMS = {
    "amd64": {
        "runner": "ubuntu-latest",
        "triple": "x86_64-linux-gnu",
        "rust_target": "x86_64-unknown-linux-gnu",
    },
    "arm64": {
        "runner": "ubuntu-24.04-arm",
        "triple": "aarch64-linux-gnu",
        "rust_target": "aarch64-unknown-linux-gnu",
    },
}

RESOLVE_SUITE_OUTPUTS = {
    "suite",
    "glibc_floor",
    "gst_runtime_minor",
    "gst_plugins_rs_rev",
    "gst_plugins_rs_commit",
}


def triggers(doc: dict) -> dict:
    # PyYAML resolves the bare key `on:` to the boolean True (YAML 1.1 tags).
    return doc.get("on", doc.get(True, {}))


def run_scripts(job: dict) -> list[str]:
    return [step["run"] for step in job.get("steps", []) if isinstance(step.get("run"), str)]


def check(doc: dict) -> list[str]:
    problems: list[str] = []

    def require(condition: object, message: str) -> None:
        if not condition:
            problems.append(message)

    on = triggers(doc)
    require(set(on) == {"workflow_dispatch"}, "release workflow must trigger on workflow_dispatch only")
    require(
        doc.get("permissions") == {"contents": "read"},
        "release workflow top-level permissions must be exactly contents: read",
    )
    require(
        doc.get("concurrency", {}).get("cancel-in-progress") is False,
        "release workflow must never cancel a publish mid-run",
    )

    publish_input = on.get("workflow_dispatch", {}).get("inputs", {}).get("publish")
    require(isinstance(publish_input, dict), "workflow_dispatch must expose a `publish` input")
    if isinstance(publish_input, dict):
        require(publish_input.get("type") == "boolean", "`publish` input must be a boolean")
        require(publish_input.get("default") is True, "`publish` input must default to true")

    jobs = doc.get("jobs", {})

    resolve = jobs.get("resolve-suite")
    require(isinstance(resolve, dict), "release workflow must define a `resolve-suite` prepare job")
    if isinstance(resolve, dict):
        require(
            RESOLVE_SUITE_OUTPUTS <= set(resolve.get("outputs", {})),
            f"`resolve-suite` must publish {sorted(RESOLVE_SUITE_OUTPUTS)} as job outputs",
        )
        require(
            "container" not in resolve,
            "`resolve-suite` must not be containerized — it is what selects the container",
        )

    build = jobs.get("build")
    require(isinstance(build, dict), "release workflow must define a `build` job")
    if not isinstance(build, dict):
        return problems

    require("resolve-suite" in build.get("needs", []), "`build` must take `needs: resolve-suite`")
    container = build.get("container")
    require(isinstance(container, dict), "`build` must run in a container")
    if isinstance(container, dict):
        require(
            container.get("image") == CONTAINER_IMAGE,
            f"`build` container image must be {CONTAINER_IMAGE!r}",
        )
    require(
        build.get("runs-on") == "${{ matrix.runner }}",
        "`build` must stay on the per-arch native runner",
    )

    arms = {arm.get("arch"): arm for arm in build.get("strategy", {}).get("matrix", {}).get("include", [])}
    require(set(arms) == set(EXPECTED_ARMS), f"`build` matrix arms must be {sorted(EXPECTED_ARMS)}")
    for arch, expected in EXPECTED_ARMS.items():
        arm = arms.get(arch)
        if arm is None:
            continue
        for field, value in expected.items():
            require(
                arm.get(field) == value,
                f"`build` matrix arm {arch} must keep {field}={value!r}, got {arm.get(field)!r}",
            )

    scripts = run_scripts(build)
    joined = "\n".join(scripts)

    require(
        not any(line.strip().startswith("sudo ") for line in joined.splitlines()),
        "`build` runs as container root — no step may call sudo",
    )

    gate_steps = [script for script in scripts if GLIBC_GATE in script]
    require(gate_steps, f"`build` must run {GLIBC_GATE} on the built artifacts")
    for script in gate_steps:
        require(ENGINE_ELF in script, f"the GLIBC gate must inspect {ENGINE_ELF}")
        require(PLUGIN_ELF in script, f"the GLIBC gate must inspect {PLUGIN_ELF}")

    package_steps = [step for step in build.get("steps", []) if "fpm -s dir -t deb" in (step.get("run") or "")]
    require(len(package_steps) == 1, "`build` must have exactly one fpm packaging step")
    for step in package_steps:
        require(LIBC_DEPENDS in step["run"], f"the fpm invocation must carry {LIBC_DEPENDS}")
        require(
            step.get("env", {}).get("GLIBC_FLOOR") == GLIBC_FLOOR_OUTPUT,
            "the packaging step must read GLIBC_FLOOR from the resolve-suite output",
        )

    require(
        any('dpkg-deb -f "${deb}" Depends' in script for script in scripts),
        "`build` must read the libc6 floor back off the packaged .deb",
    )

    install_smoke = jobs.get("install-smoke")
    require(isinstance(install_smoke, dict), "release workflow must define an `install-smoke` job")
    if isinstance(install_smoke, dict):
        require(install_smoke.get("needs") == "build", "`install-smoke` must run after `build`")
        require(
            install_smoke.get("runs-on") == "${{ matrix.runner }}",
            "`install-smoke` must use the package architecture's native runner",
        )
        require(
            any(
                "tests/ci/deb-install-smoke.sh" in script
                for script in run_scripts(install_smoke)
            ),
            "`install-smoke` must run the clean-container package smoke",
        )

    publish = jobs.get("sign-and-publish", {})
    require(
        publish.get("if") == "${{ inputs.publish }}",
        "`sign-and-publish` must be gated on the `publish` input so validation runs cannot release",
    )
    require(
        "container" not in publish,
        "`sign-and-publish` must not be containerized — it publishes, it does not build",
    )

    return problems


def drop_container(doc: dict) -> None:
    del doc["jobs"]["build"]["container"]


def hardcode_container_suite(doc: dict) -> None:
    doc["jobs"]["build"]["container"]["image"] = "debian:bookworm-slim"


def drop_resolve_suite_dependency(doc: dict) -> None:
    doc["jobs"]["build"]["needs"] = ["calculate-version", "cache-maintenance"]


def drop_second_matrix_arm(doc: dict) -> None:
    include = doc["jobs"]["build"]["strategy"]["matrix"]["include"]
    doc["jobs"]["build"]["strategy"]["matrix"]["include"] = include[:1]


def move_arm64_off_its_native_runner(doc: dict) -> None:
    for arm in doc["jobs"]["build"]["strategy"]["matrix"]["include"]:
        if arm["arch"] == "arm64":
            arm["runner"] = "ubuntu-latest"


def drop_libc_floor_depends(doc: dict) -> None:
    for step in doc["jobs"]["build"]["steps"]:
        if "fpm -s dir -t deb" in (step.get("run") or ""):
            step["run"] = step["run"].replace(LIBC_DEPENDS + " \\\n", "")


def drop_glibc_floor_env(doc: dict) -> None:
    for step in doc["jobs"]["build"]["steps"]:
        if "fpm -s dir -t deb" in (step.get("run") or ""):
            step["env"]["GLIBC_FLOOR"] = "2.36"


def skip_the_plugin_in_the_glibc_gate(doc: dict) -> None:
    for step in doc["jobs"]["build"]["steps"]:
        if GLIBC_GATE in (step.get("run") or ""):
            step["run"] = f"{GLIBC_GATE} {ENGINE_ELF}\n"


def drop_install_smoke(doc: dict) -> None:
    del doc["jobs"]["install-smoke"]


def ungate_publish(doc: dict) -> None:
    del doc["jobs"]["sign-and-publish"]["if"]


def drop_publish_input(doc: dict) -> None:
    del triggers(doc)["workflow_dispatch"]["inputs"]["publish"]


def reintroduce_sudo(doc: dict) -> None:
    doc["jobs"]["build"]["steps"][0]["run"] = "sudo apt-get update\n"


MUTATIONS = {
    "uncontainerized-build": drop_container,
    "literal-container-suite": hardcode_container_suite,
    "build-drops-resolve-suite": drop_resolve_suite_dependency,
    "single-matrix-arm": drop_second_matrix_arm,
    "arm64-off-native-runner": move_arm64_off_its_native_runner,
    "fpm-without-libc-floor": drop_libc_floor_depends,
    "libc-floor-relitigated-as-a-literal": drop_glibc_floor_env,
    "glibc-gate-skips-the-plugin": skip_the_plugin_in_the_glibc_gate,
    "no-clean-container-install-smoke": drop_install_smoke,
    "ungated-publish": ungate_publish,
    "no-publish-input": drop_publish_input,
    "sudo-returns": reintroduce_sudo,
}


def self_test(doc: dict) -> int:
    survivors = []
    for name, mutate in MUTATIONS.items():
        mutated = copy.deepcopy(doc)
        mutate(mutated)
        if not check(mutated):
            survivors.append(name)
    if survivors:
        print("mutations unexpectedly passed:", file=sys.stderr)
        for name in survivors:
            print(f" - {name}", file=sys.stderr)
        return 1
    print(f"release container contract self-test: PASS ({len(MUTATIONS)} mutations rejected)")
    return 0


def main(argv: list[str]) -> int:
    doc = yaml.safe_load(RELEASE_WORKFLOW.read_text())
    problems = check(doc)
    if problems:
        print("release container contract failed:", file=sys.stderr)
        for problem in problems:
            print(f" - {problem}", file=sys.stderr)
        return 1
    print("release container contract: PASS")
    if "--self-test" in argv:
        return self_test(doc)
    return 0


if __name__ == "__main__":
    raise SystemExit(main(sys.argv[1:]))
