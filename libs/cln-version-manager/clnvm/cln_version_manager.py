from dataclasses import dataclass
from io import BytesIO, StringIO
import hashlib
import logging
import os
from pathlib import Path
import re
import subprocess
import sys
import tarfile
from typing import Dict, List, Optional, Tuple, Union
import shutil
from multiprocessing.pool import ThreadPool as Pool

import requests
from clnvm.utils import NodeVersion
from clnvm.errors import (
    UnrunnableVersion,
    HashMismatch,
    VersionMismatch,
    SignatureVerificationFailed,
)

PathLike = Union[os.PathLike, str]

# Unless the URL is an absolute URL, use this prefix to complete the URL.
BASE_URL = "https://storage.googleapis.com/greenlight-artifacts/cln"
MANIFEST_URL = f"{BASE_URL}/manifest.json"
PUBKEY_FINGERPRINT = "1E832A80A25B69C6C7123285AB5187B13F8DD139"
PUBKEY_URL = f"{BASE_URL}/{PUBKEY_FINGERPRINT}.pub"
_HTTP_TIMEOUT = (5, 30)  # Connect and read timeouts in seconds.
_LIGHTNINGD_REL_PATH = Path("usr/local/bin/lightningd")
_BIN_REL_PATH = Path("usr/local/bin")
GPG_OPTS = ["--no-default-keyring", "--keyring=/tmp/clnvm-keyring.gpg"]


@dataclass
class VersionDescriptor:
    tag: str
    url: str
    checksum: str
    signature: Optional[str] = None


logger = logging.getLogger(__name__)


# Matches tags like ``v25.12``, ``v25.12.``, ``v25.12gl1`` or ``v0.11.2gl2``.
# Group 1 is the dotted numeric base, group 2 the optional greenlight (``glN``)
# revision.
_VERSION_RE = re.compile(r"^v?(\d+(?:\.\d+)*)\.?(?:gl(\d+))?$")


def version_sort_key(tag: str) -> Optional[Tuple[Tuple[int, ...], int]]:
    """Return a deterministic sort key for a CLN version tag.

    The key is ``(base, glrev)`` where ``base`` is the tuple of numeric
    version components and ``glrev`` is the greenlight suffix revision
    (``-1`` when there is no ``glN`` suffix, so a plain upstream build sorts
    just below its greenlight counterpart). Returns ``None`` for tags that
    are not numbered releases, e.g. ``main``, so callers can skip them.
    """
    m = _VERSION_RE.match(tag)
    if m is None:
        return None
    base = tuple(int(p) for p in m.group(1).split("."))
    glrev = int(m.group(2)) if m.group(2) is not None else -1
    return base, glrev


def version_base(tag: str) -> Optional[Tuple[int, ...]]:
    """Return the numeric base version, ignoring any ``glN`` suffix.

    Used to compare against the supported-version bounds, which are
    expressed without the greenlight suffix (the signer reports e.g.
    ``v25.12``, which must match both ``v25.12`` and ``v25.12gl1``).
    """
    key = version_sort_key(tag)
    return key[0] if key is not None else None


def _get_cache_dir() -> Path:
    cln_cache_dir = os.environ.get("CLNVM_CACHE_DIR")
    if cln_cache_dir is not None:
        return Path(cln_cache_dir).resolve()

    xdg_cache_home = os.environ.get("XDG_CACHE_HOME")
    if xdg_cache_home is not None:
        return Path(xdg_cache_home).resolve() / "clnvm"

    else:
        return Path("~/.cache").expanduser().resolve() / "clnvm"


def _ensure_pubkey() -> Path:
    """Ensure we have the pubkey that signs the releases in the cache.

    Download if we don't yet, and verify the fingerprint matches.
    """
    fpath = _get_cache_dir()
    fpath.mkdir(parents=True, exist_ok=True)
    pubkey_path = fpath / f"{PUBKEY_FINGERPRINT}.asc"

    # Check if the key is already imported in the GPG keyring
    try:
        result = subprocess.run(
            ["gpg", *GPG_OPTS, "--list-keys", "--with-colons", PUBKEY_FINGERPRINT],
            capture_output=True,
            text=True,
            check=False,
        )
        if result.returncode == 0:
            logger.debug("Public key already imported in keyring.")
            return pubkey_path
    except Exception:
        pass  # Key not found, continue with download/import

    if not pubkey_path.exists():
        logger.debug("Fetching public key from %s", PUBKEY_URL)
        pubkey_response = requests.get(PUBKEY_URL, timeout=_HTTP_TIMEOUT)
        if pubkey_response.status_code != 200:
            raise ValueError(
                f"Failed to fetch public key: {pubkey_response.status_code}"
            )
        with Path(pubkey_path).open(mode="w") as f:
            f.write(pubkey_response.text)

    # Import the key
    try:
        subprocess.check_call(["gpg", *GPG_OPTS, "--import", pubkey_path])
    except Exception as e:
        raise ValueError(f"Failed to import public key: {e}")

    # Verify the fingerprint matches what we expect
    try:
        result = subprocess.run(
            ["gpg", *GPG_OPTS, "--list-keys", "--with-colons", "--fingerprint"],
            capture_output=True,
            text=True,
            check=True,
        )
        # Parse the output to find the fingerprint
        found_fingerprint = False
        for line in result.stdout.split("\n"):
            if line.startswith("fpr:"):
                # Format is: fpr:::::::::FINGERPRINT:
                parts = line.split(":")
                if len(parts) >= 10 and parts[9] == PUBKEY_FINGERPRINT:
                    found_fingerprint = True
                    break

        if not found_fingerprint:
            raise ValueError(
                f"Imported key fingerprint does not match expected {PUBKEY_FINGERPRINT}"
            )

        logger.debug(
            "Imported and verified public key with fingerprint %s", PUBKEY_FINGERPRINT
        )
    except subprocess.CalledProcessError as e:
        raise ValueError(f"Failed to verify key fingerprint: {e}")

    return pubkey_path


def _verify_signature(
    file_path: Path,
    signature: str,
    tag: str,
    pubkey_fingerprint: str = PUBKEY_FINGERPRINT,
) -> None:
    """
    Verify the GPG signature of a file.

    Args:
        file_path: Path to the file to verify
        signature: The ASCII-armored PGP signature
        tag: Version tag (for error messages)
        pubkey_fingerprint: The fingerprint of the public key to use

    Raises:
        SignatureVerificationFailed: If signature verification fails
    """
    logger.debug("Verifying GPG signature for version %s", tag)

    pubkey_path = _ensure_pubkey()
    sig_file = Path(file_path.parent / "signature.asc")
    with sig_file.open(mode="w") as f:
        f.write(signature)
    try:
        subprocess.check_call(["gpg", *GPG_OPTS, "--verify", sig_file, file_path])
    except Exception as e:
        raise SignatureVerificationFailed(
            tag=tag, reason=f"Invalid signature: {repr(e)}"
        )

    logger.debug(
        "Successfully verified signature for version %s with key",
        tag,
    )


def _get_cln_version_path(cln_path: Optional[PathLike] = None) -> Path:
    """
    Retrieve the path where all cln-versions are stored
    """
    if cln_path is not None:
        return Path(cln_path).resolve()
    return _get_cache_dir()


class ClnVersionManager:
    def __init__(
        self,
        cln_path: Optional[PathLike] = None,
        cln_versions: Optional[List[VersionDescriptor]] = None,
    ):
        self._cln_path: Path = _get_cln_version_path(cln_path)
        if cln_versions is not None:
            self._cln_versions = cln_versions
        else:
            self.update()

    def update(self) -> None:
        """Fetch the manifest, and populate our list of versions."""
        manifest = requests.get(MANIFEST_URL, timeout=_HTTP_TIMEOUT).json()
        versions = [
            VersionDescriptor(
                tag=k,
                url=f"{BASE_URL}/{v['filename']}",
                checksum=v["sha256"],
                signature=v.get("signature"),
            )
            for k, v in manifest["versions"].items()
        ]
        self._cln_versions = versions

    def get_versions(self) -> List[VersionDescriptor]:
        """
        Retrieves the list of Core Lightning versions
        """
        return self._cln_versions

    def is_available(self, cln_version: VersionDescriptor) -> bool:
        target_path = self.get_target_path(cln_version)
        return os.path.exists(target_path)

    def get_all(self, force: bool = False) -> Dict[str, NodeVersion]:
        """
        Downloads all versions of Core Lightning

        Args:
            force (False): If force is True the data will be overriden
        """
        versions = list(self.get_versions())

        def do_download(
            version: VersionDescriptor,
        ) -> Optional[Tuple[str, NodeVersion]]:
            try:
                return version.tag, self.get(version, force)
            except Exception:
                logger.exception(
                    "Failed to download %s. This version will be ignored", version.tag
                )
                return None

        def do() -> List[Tuple[str, NodeVersion]]:
            with Pool(10) as p:
                data = p.map(do_download, versions)

            return [t for t in data if t is not None]

        return dict(do())

    def get_target_path(self, cln_version: VersionDescriptor) -> Path:
        """Computes the path corresponding to which a cln version should be downloaded"""
        return Path(self._cln_path) / cln_version.checksum / cln_version.tag

    def get_descriptor_from_tag(self, tag: str) -> VersionDescriptor:
        cln_dict = {d.tag: d for d in self._cln_versions}
        descriptor = cln_dict.get(tag, None)

        if descriptor is None:
            raise ValueError(f"Failed to find version {tag}")

        return descriptor

    def supported_versions(
        self, lowest: str, highest: str
    ) -> List[VersionDescriptor]:
        """Return the supported versions, sorted ascending.

        A version is supported when its base version (ignoring the ``glN``
        suffix) lies within ``[lowest, highest]`` inclusive. Tags that are
        not numbered releases (e.g. ``main``) are dropped.
        """
        low = version_base(lowest)
        high = version_base(highest)
        if low is None or high is None:
            raise ValueError(
                f"Invalid version bounds: lowest={lowest!r}, highest={highest!r}"
            )

        selected = []
        for d in self.get_versions():
            key = version_sort_key(d.tag)
            if key is not None and low <= key[0] <= high:
                selected.append((key, d))

        selected.sort(key=lambda kd: kd[0])
        return [d for _, d in selected]

    def latest_supported(self, lowest: str, highest: str) -> NodeVersion:
        """Return the newest supported version within ``[lowest, highest]``.

        Deterministic: versions are ordered by ``(base, glrev)`` so the
        greenlight build wins over the plain upstream build of the same base
        version. Use this rather than :meth:`latest` so that newer-but-
        unsupported releases present in the manifest are never picked up.
        """
        supported = self.supported_versions(lowest, highest)
        if not supported:
            raise ValueError(
                f"No CLN version available in range [{lowest}, {highest}]"
            )
        return self.get(supported[-1])

    def latest(self) -> NodeVersion:
        candidates = []
        for d in self.get_versions():
            key = version_sort_key(d.tag)
            if key is not None:
                candidates.append((key, d))
        if not candidates:
            raise ValueError("No numbered CLN version available in the manifest")
        _, latest = max(candidates, key=lambda kd: kd[0])
        return self.get(latest)

    def get(self, cln_version: VersionDescriptor, force: bool = False) -> NodeVersion:
        """
        Ensures the provided version exists.
        It returns the path to the corresponding binary
        """
        target_path = self.get_target_path(cln_version)

        if not os.path.exists(target_path):
            self._download(cln_version, target_path)
        elif force:
            shutil.rmtree(target_path)
            self._download(cln_version, target_path)
        else:
            # Files are already downloaded
            # We don't do anything
            pass

        return NodeVersion(
            name=cln_version.tag,
            lightningd=target_path / _LIGHTNINGD_REL_PATH,
            bin_path=target_path / _BIN_REL_PATH,
            root_path=target_path,
        )

    def _download(
        self,
        cln_version: VersionDescriptor,
        target_path: Path,
        verify_tag: bool = False,
    ) -> None:
        """Downloads the provided cln_version"""
        tag = cln_version.tag
        logger.info("Downloading version %s to %s", tag, target_path)

        # Write to a temporary file and compute hash in one pass
        import tempfile

        tmp_dir = tempfile.mkdtemp()
        tmp_file = Path(tmp_dir) / "download.tar"

        try:
            m = hashlib.sha256()
            with requests.get(
                cln_version.url, stream=True, timeout=_HTTP_TIMEOUT
            ) as response:
                if response.status_code != 200:
                    logger.warning(
                        "Failed to retrieve %s: %s - %s",
                        tag,
                        response.status_code,
                        response.content[:124],
                    )
                    raise Exception(f"Failed to find version {tag}")

                with open(tmp_file, "wb") as f:
                    for chunk in response.iter_content(chunk_size=8192):
                        if chunk:
                            f.write(chunk)
                            m.update(chunk)

            content_sha = m.hexdigest()
            logger.debug("Downloaded version %s with checksum %s", tag, content_sha)

            # Verify signature if available
            if cln_version.signature:
                logger.info("Verifying GPG signature for version %s", tag)
                _verify_signature(tmp_file, cln_version.signature, tag)
            else:
                logger.warning("No signature available for version %s", tag)

            # Check the hash
            ignore_hash = bool(os.environ.get("GL_TESTING_IGNORE_HASH", False))
            if ignore_hash:
                logger.warning(
                    "Checking the hash of remote versions is disabled which is unsafe. "
                    "Try to unset GL_TESTING_IGNORE_HASH"
                )

            if (not ignore_hash) and content_sha != cln_version.checksum:
                raise HashMismatch(
                    tag=cln_version.tag,
                    expected=cln_version.checksum,
                    actual=content_sha,
                )

            # We extract the downloaded tar-file in the section below.
            # In python 3.12 the `filter`-argument was introduced
            # to `TarFile.extractall`.
            #
            # Using this argument provide us extra security against
            # malicious .tar-files.
            #
            # The extra security is nice to have. We used the hash and
            # signature to check the authenticity of our .tar-files above.
            #
            # We'll use the filter argument if it is available.
            # In the other case we rely on the hash to keep our users safe
            tf = tarfile.open(str(tmp_file))

            current_version = sys.version_info
            if current_version.minor >= 12:
                tf.extractall(path=target_path, filter="data")
            else:
                tf.extractall(path=target_path)

        finally:
            # Clean up temporary file
            shutil.rmtree(tmp_dir)

        if verify_tag:
            try:
                # We verify if the path matches the version
                lightningd_path = target_path / _LIGHTNINGD_REL_PATH
                version = (
                    subprocess.check_output([lightningd_path, "--version"])
                    .strip()
                    .decode("ASCII")
                )
            except Exception as e:
                # Clean-up the bad version
                shutil.rmtree(target_path)
                raise UnrunnableVersion(tag=cln_version.tag) from e

            if version != tag:
                # Clean-up the bad version
                shutil.rmtree(target_path)
                raise VersionMismatch(expected=tag, actual=version)

        return
