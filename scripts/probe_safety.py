"""Small fail-closed helpers for explicitly invoked local probe sandboxes."""

import os
from pathlib import Path


def verified_node_root(root, *, home=None):
    """Reject a Node read exception that covers a user's broad private tree.

    This limits one sandbox exception; it is not a complete sandbox guarantee.
    Callers still need to restrict the child environment and network separately.
    """
    root = Path(root).resolve(strict=True)
    home = Path.home().resolve() if home is None else Path(home).resolve()
    broad = [
        Path("/Users"),
        Path("/Volumes"),
        Path("/private/var/folders"),
        Path("/private/tmp"),
        home,
        home / ".local" / "share",
    ]
    sensitive = [
        home / name
        for name in (
            ".ssh",
            ".gnupg",
            ".aws",
            ".config",
            "Desktop",
            "Documents",
            "Downloads",
        )
    ]
    if (
        not root.is_dir()
        or any(path == root or path.is_relative_to(root) for path in broad)
        or root.parent in (Path("/Users"), Path("/Volumes"))
        or root.is_relative_to(Path("/private/var/folders"))
        or any(
            root == path or root.is_relative_to(path) or path.is_relative_to(root)
            for path in sensitive
        )
    ):
        raise RuntimeError("Node installation root is too broad for a probe sandbox")
    return root


def node_root_for(executable):
    executable = Path(executable).resolve(strict=True)
    if (
        executable.name != "node"
        or executable.parent.name != "bin"
        or not executable.is_file()
        or not os.access(executable, os.X_OK)
    ):
        raise RuntimeError("A Node executable in a dedicated bin directory is required")
    return verified_node_root(executable.parent.parent)


def open_private_log(path):
    """Create a new operator-selected log without granting group or other access."""
    fd = os.open(path, os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o600)
    try:
        return os.fdopen(fd, "w", encoding="utf-8")
    except BaseException:
        os.close(fd)
        raise
