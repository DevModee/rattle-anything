import importlib.util
import json
import os
import sys

sys.dont_write_bytecode = True


def main() -> int:
    if len(sys.argv) != 2:
        sys.stderr.write("driver error: expected path to original Python file\n")
        return 1

    original_path = sys.argv[1]
    proto_out = sys.stdout
    sys.stdout = sys.stderr

    orig_dir = os.path.dirname(os.path.abspath(original_path))
    if orig_dir and orig_dir not in sys.path:
        sys.path.append(orig_dir)

    try:
        spec = importlib.util.spec_from_file_location(
            "rattle_anything_original", original_path
        )
        if spec is None or spec.loader is None:
            raise RuntimeError(f"cannot load module from {original_path}")
        module = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(module)
    except BaseException as exc:
        sys.stderr.write(
            f"driver error: failed to import {original_path}: "
            f"{type(exc).__name__}: {exc}\n"
        )
        return 1

    for line_no, raw_line in enumerate(sys.stdin, start=1):
        line = raw_line.strip()
        if not line:
            sys.stderr.write(f"driver error: blank request at line {line_no}\n")
            return 1
        try:
            req = json.loads(line)
        except json.JSONDecodeError as exc:
            sys.stderr.write(
                f"driver error: invalid JSON at line {line_no}: {exc}\n"
            )
            return 1

        if (
            not isinstance(req, dict)
            or not isinstance(req.get("fn"), str)
            or not isinstance(req.get("args"), list)
        ):
            sys.stderr.write(
                f"driver error: invalid request shape at line {line_no}\n"
            )
            return 1

        fn_name = req["fn"]
        args = req["args"]
        func = module.__dict__.get(fn_name)
        if not callable(func):
            sys.stderr.write(
                f"driver error: callable {fn_name!r} not found in {original_path}\n"
            )
            return 1

        try:
            result = func(*args)
        except Exception as exc:
            payload = {
                "fn": fn_name,
                "args": args,
                "error": type(exc).__name__,
            }
        else:
            if isinstance(result, bool):
                value = bool(result)
            elif isinstance(result, int):
                value = int(result)
            else:
                sys.stderr.write(
                    f"driver error: {fn_name} returned unsupported type "
                    f"{type(result).__name__}\n"
                )
                return 1
            payload = {
                "fn": fn_name,
                "args": args,
                "ok": value,
            }

        proto_out.write(json.dumps(payload, separators=(",", ":")) + "\n")
        proto_out.flush()

    return 0


if __name__ == "__main__":
    raise SystemExit(main())
