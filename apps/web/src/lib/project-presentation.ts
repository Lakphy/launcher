import type { Project } from '@launcher/client'

export const PROJECTLESS_NAME = 'No project'

function normalizePath(path: string): string {
  return path.replace(/[\\/]+$/, '')
}

export function isProjectlessPath(
  path: string | null | undefined,
  projectlessRoot?: string | null,
): boolean {
  if (!path || !projectlessRoot) return false
  const normalizedPath = normalizePath(path)
  const normalizedRoot = normalizePath(projectlessRoot)
  if (!normalizedRoot) return false
  return (
    normalizedPath === normalizedRoot
    || normalizedPath.startsWith(`${normalizedRoot}/`)
    || normalizedPath.startsWith(`${normalizedRoot}\\`)
  )
}

export function isProjectlessProject(
  project: Pick<Project, 'name' | 'projectless'> & { path?: string },
  projectlessRoot?: string | null,
): boolean {
  return project.projectless ?? (
    project.name === PROJECTLESS_NAME
    || isProjectlessPath(project.path, projectlessRoot)
  )
}

export function projectDisplayName(
  project: Pick<Project, 'name' | 'projectless'> & { path?: string },
  projectlessName: string,
  projectlessRoot?: string | null,
): string {
  return isProjectlessProject(project, projectlessRoot) ? projectlessName : project.name
}
