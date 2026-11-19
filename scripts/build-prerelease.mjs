#!/usr/bin/env node
/**
 * Builds a one-off pre-release installer.
 *
 * The version is derived from the version in `src-tauri/tauri.conf.json` (which
 * release-please keeps at the last *released* version): the patch level is
 * bumped and a random numeric pre-release identifier is appended, e.g.
 * `0.3.0` -> `0.3.1-41287`.
 *
 * That ordering is deliberate. Under semver, `0.3.1-41287` sorts *above* the
 * released `0.3.0` but *below* both `0.3.1` and `0.4.0`, so the installed
 * pre-release is never rolled back to the release it was built from, and the
 * next real release is still offered to it as an update. The random suffix
 * keeps repeated pre-release builds from colliding with each other.
 *
 * The identifier is a single number in 1..65535 because that is what the MSI
 * bundler accepts (WiX rejects alphanumeric pre-release identifiers and caps
 * the field at 65535).
 *
 * Nothing on disk is modified. The version rides in on `--config`, which the
 * CLI forwards to the build through `TAURI_CONFIG`; that drives the version the
 * app reports at runtime -- and therefore what the updater compares -- plus the
 * installer name. The one place it does not reach is the Windows
 * file-properties version string, which `winresource` always takes from
 * `CARGO_PKG_VERSION`, so Explorer shows the released version for these builds.
 *
 * Usage:
 *   pnpm prerelease                      # defaults to --bundles nsis on Windows
 *   pnpm prerelease --suffix 7           # force a specific identifier
 *   pnpm prerelease --bundles msi,nsis   # extra args go to `tauri build`
 */
import { spawnSync } from "node:child_process";
import { randomInt } from "node:crypto";
import { existsSync, readFileSync, readdirSync, statSync } from "node:fs";
import { createRequire } from "node:module";
import { dirname, join, resolve } from "node:path";
import { fileURLToPath } from "node:url";

const root = resolve(dirname(fileURLToPath(import.meta.url)), "..");

const TAURI_CONFIG = "src-tauri/tauri.conf.json";

const MAX_SUFFIX = 65535;

function fail(message) {
	console.error(`error: ${message}`);
	process.exit(1);
}

function parseArgs(argv) {
	let suffix = null;
	const forwarded = [];

	for (let i = 0; i < argv.length; i++) {
		if (argv[i] === "--suffix") {
			suffix = argv[++i];
			if (!/^[1-9][0-9]*$/.test(suffix ?? "") || Number(suffix) > MAX_SUFFIX) {
				fail(`--suffix must be a whole number between 1 and ${MAX_SUFFIX}`);
			}
		} else {
			forwarded.push(argv[i]);
		}
	}

	return { suffix, forwarded };
}

/** The released version we are building past. */
function releasedVersion() {
	const config = JSON.parse(readFileSync(join(root, TAURI_CONFIG), "utf8"));
	if (!config.version) fail(`${TAURI_CONFIG} has no "version"`);
	return config.version;
}

/** `0.3.0` (or `0.3.0-2`) plus a pre-release identifier becomes `0.3.1-<suffix>`. */
function prereleaseVersion(base, suffix) {
	const match = base.match(/^(\d+)\.(\d+)\.(\d+)/);
	if (!match) fail(`current version "${base}" is not a semver version`);
	const [, major, minor, patch] = match;
	return `${major}.${minor}.${Number(patch) + 1}-${suffix}`;
}

function tauriBuildArgs(version, forwarded) {
	// Updater artifacts would need the signing key, and a pre-release is never
	// served as an update to anyone, so skip them.
	const overrides = { version, bundle: { createUpdaterArtifacts: false } };
	const args = ["build", "--config", JSON.stringify(overrides), ...forwarded];
	// Windows bundles NSIS and MSI by default; MSI needs a WiX download and is
	// not what we ship, so keep one-off builds to the installer we actually use.
	const bundlesGiven = forwarded.some(
		(arg) => arg === "--bundles" || arg === "-b",
	);
	if (process.platform === "win32" && !bundlesGiven)
		args.push("--bundles", "nsis");
	return args;
}

/** Locates the Tauri CLI entry point the way `pnpm tauri` would. */
function resolveTauriCli() {
	try {
		return createRequire(import.meta.url).resolve("@tauri-apps/cli/tauri.js");
	} catch {
		fail("@tauri-apps/cli is not installed; run `pnpm install` first");
	}
}

function runTauriBuild(version, forwarded) {
	const cli = resolveTauriCli();
	const args = tauriBuildArgs(version, forwarded);
	console.log(`> tauri ${args.join(" ")}\n`);
	return spawnSync(process.execPath, [cli, ...args], {
		cwd: root,
		stdio: "inherit",
	});
}

/** Lists bundles whose file name carries the version we just built. */
function findBundles(version) {
	const bundleRoot = join(root, "target/release/bundle");
	if (!existsSync(bundleRoot)) return [];

	return readdirSync(bundleRoot)
		.flatMap((dir) => {
			const subdir = join(bundleRoot, dir);
			if (!statSync(subdir).isDirectory()) return [];
			return readdirSync(subdir).map((name) => join(subdir, name));
		})
		.filter((file) => file.includes(version));
}

const { suffix, forwarded } = parseArgs(process.argv.slice(2));
const released = releasedVersion();
const version = prereleaseVersion(
	released,
	suffix ?? String(randomInt(1, MAX_SUFFIX + 1)),
);

console.log(`Building pre-release ${version} (from ${released})\n`);

const result = runTauriBuild(version, forwarded);
if (result.error) fail(`could not run the Tauri CLI: ${result.error.message}`);
if (result.status !== 0) process.exit(result.status ?? 1);

const bundles = findBundles(version);
console.log(`\nBuilt pre-release ${version}:`);
for (const bundle of bundles) console.log(`  ${bundle}`);
if (bundles.length === 0)
	console.log(
		"  (no bundle file matched the version -- check the build output above)",
	);
