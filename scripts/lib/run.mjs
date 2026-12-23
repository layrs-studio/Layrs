import { spawn } from "node:child_process";

/** Runs a command with inherited output; rejects unless it exits with code 0. */
export function run(command, args, options = {}) {
  // On Windows pnpm is a .cmd file, which only cmd.exe can start.
  const [program, programArgs] =
    process.platform === "win32" && command === "pnpm" ? ["cmd.exe", ["/d", "/s", "/c", command, ...args]] : [command, args];
  return new Promise((resolveCommand, rejectCommand) => {
    const child = spawn(program, programArgs, { ...options, stdio: "inherit" });
    child.on("error", rejectCommand);
    child.on("exit", (code, signal) => {
      if (code === 0) resolveCommand();
      else rejectCommand(new Error(`${command} ${args.join(" ")} exited with ${signal ?? code}`));
    });
  });
}
