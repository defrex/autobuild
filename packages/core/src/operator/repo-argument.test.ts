import { describe, expect, test } from 'bun:test'
import { MemoryBuildStore } from '../store/memory'
import { buildRegistry, RegistryError, TOOLS } from './registry'

const REPO = 'https://github.com/acme/widgets'

describe('the repo argument contract', () => {
  test('every tool states the contract for a repository or missing repo', () => {
    for (const tool of TOOLS) {
      const messages = (input: unknown) => {
        const parsed = tool.inputSchema.safeParse(input)
        return parsed.success ? [] : parsed.error.issues.map((issue) => issue.message)
      }
      expect({
        tool: tool.name,
        found: messages({ repository: REPO }).some((m) =>
          m.startsWith('unexpected argument `repository`'),
        ),
      }).toEqual({ tool: tool.name, found: true })
      expect({
        tool: tool.name,
        found: messages({}).some((m) => m.startsWith('missing `repo`')),
      }).toEqual({ tool: tool.name, found: true })
    }
  })

  test('registry calls refuse a repository argument before validating anything else', async () => {
    const registry = buildRegistry({ store: new MemoryBuildStore() })
    for (const tool of registry.entries) {
      const refused = await registry.call(tool.name, { repo: REPO, repository: REPO }).then(
        () => undefined,
        (error: unknown) => error,
      )
      expect(refused).toBeInstanceOf(RegistryError)
      expect({ tool: tool.name, body: (refused as RegistryError).body }).toMatchObject({
        tool: tool.name,
        body: { kind: 'validation', code: 'repo-argument' },
      })
    }
  })
})
