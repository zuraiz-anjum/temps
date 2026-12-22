// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { describe, expect, test } from 'bun:test'
import {
  BACKGROUND_HEADER,
  IN_USE_MS,
  createSessionActivity,
} from './session-activity'

function setup() {
  let time = 1_000_000
  let keepAlives = 0
  const activity = createSessionActivity({
    keepAlive: () => {
      keepAlives += 1
    },
    now: () => time,
  })
  return {
    activity,
    wait: (ms: number) => {
      time += ms
    },
    marked: () =>
      activity
        .mark(new Request('http://localhost/api/user/me'))
        .headers.has(BACKGROUND_HEADER),
    keepAlives: () => keepAlives,
  }
}

describe('telling the server which requests somebody asked for', () => {
  test('a page nobody touches marks its own refreshes', () => {
    const page = setup()
    expect(page.marked()).toBe(false)
    page.wait(IN_USE_MS + 1)
    expect(page.marked()).toBe(true)
    page.activity.input()
    expect(page.marked()).toBe(false)
  })

  test('input without a request reports itself once per interval', () => {
    const page = setup()
    page.marked()
    page.activity.input()
    expect(page.keepAlives()).toBe(0)

    page.wait(IN_USE_MS + 1)
    for (let key = 0; key < 20; key += 1) page.activity.input()
    expect(page.keepAlives()).toBe(1)

    page.wait(IN_USE_MS + 1)
    page.activity.input()
    expect(page.keepAlives()).toBe(2)
  })

  test('a request somebody asked for needs no report of its own', () => {
    const page = setup()
    page.wait(IN_USE_MS - 1)
    page.marked()
    page.wait(2)
    page.activity.input()
    expect(page.keepAlives()).toBe(0)
  })
})
