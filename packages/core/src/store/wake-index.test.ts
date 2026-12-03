import { expect, test } from 'bun:test'
import { BuildFeedValidationError } from './build-feed'
import {
  parseWorkBuildQueryParams,
  resolveWorkBuildQuery,
  workBuildQueryParams,
  type WorkBuildQuery,
} from './wake-index'

const SHA = 'ab'.repeat(20)

test('the webhook lookup keys round-trip through query parameters', () => {
  for (const query of [
    { branch: 'ab/feature' },
    { ticket: { source: 'github', id: '42' } },
    { publishedSha: SHA },
  ] satisfies WorkBuildQuery[]) {
    const resolved = resolveWorkBuildQuery(query)
    expect(parseWorkBuildQueryParams(workBuildQueryParams(resolved))).toEqual(resolved)
  }
  expect(resolveWorkBuildQuery({ publishedSha: SHA.toUpperCase() })).toEqual({
    kind: 'publishedSha',
    value: SHA,
  })
})

test('a ticket key needs both parameters and counts as one key', () => {
  for (const params of [
    'ticketSource=github',
    'ticketId=42',
    'ticketSource=github&ticketId=42&branch=b',
  ])
    expect(() => parseWorkBuildQueryParams(new URLSearchParams(params))).toThrow(
      BuildFeedValidationError,
    )
})
