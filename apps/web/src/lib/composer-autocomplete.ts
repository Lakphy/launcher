import type { SlashCommand } from '@launcher/client'

export * from '@launcher/client/composer-autocomplete'

export const webGitCommands: ReadonlySet<string> = new Set(['branch', 'commit', 'diff'])

/** Desktop only intercepts an exact, argument-free invocation owned by Launcher. */
export function isLocalGitSubmission(prompt: string, commands: readonly SlashCommand[]): boolean {
  const invocation = prompt.trim()
  const name = invocation.slice(1)
  if (!invocation.startsWith('/') || !webGitCommands.has(name)) return false
  const command = commands.find((item) => item.name === name)
  return command?.template === null && (
    command.scope === 'Launcher' || (command.scope === 'Builtin' && command.bridged === true)
  )
}
