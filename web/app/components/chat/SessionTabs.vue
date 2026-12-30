<script setup lang="ts">
// The open sessions as tabs along the top edge of the chat's sheet, wide
// screens only (below lg the header keeps the title and the sidebar is a
// drawer). Each tab carries its session's dot and title; the one in view is
// a raised block, like the sidebar's current row, inside a strip with a
// gutter: flush tabs read the tinted one as the sheet's own colour. The
// preview tab (a session only looked at) has its title in italics; a double
// click keeps it. Tabs can be dragged horizontally to reorder, a middle click
// or × closes a tab, a right click opens its menu, and + starts a new
// session. Alt+1…9 picks a tab, Alt+[/] or Alt+PageUp/PageDown cycles through
// tabs, Alt+Shift+[/] or Alt+Shift+PageUp/PageDown moves the current tab, and
// Alt+W closes the one in view.
import { computed, nextTick, onBeforeUnmount, onMounted, ref, watch } from 'vue'
import { t } from '../../i18n'
import {
  closeOtherTabs,
  closeSettledTabs,
  closeTab,
  goHome,
  isUnseen,
  keepTab,
  markUnread,
  openSession,
  persistSession,
  state,
} from '../../lib/store'
import { layout } from '../../lib/layout'
import { allSessions } from '../../lib/machines'
import { moveTab, tabs } from '../../lib/state/tabs'
import type { SessionId } from '../../lib/types'
import Icon from '../ui/Icon.vue'
import Popover from '../ui/Popover.vue'
import SessionDot from '../ui/SessionDot.vue'

const isMac = typeof navigator !== 'undefined' && /Mac|iPhone|iPad/.test(navigator.platform)
const closeKey = isMac ? '⌥W' : 'Alt+W'

const DRAG_THRESHOLD = 4
const EDGE_ZONE = 36
const EDGE_MAX_SPEED = 10

const sessions = computed(() => allSessions(state.sessions))

/** The tabs whose sessions this page knows (another machine's once its list
 *  is in, plus open ephemeral sessions). */
const open = computed(() =>
  tabs.ids.flatMap((id) => {
    const s = sessions.value.find((x) => x.id === id) ?? state.ephemeralSessions.find((x) => x.id === id)
    return s ? [s] : []
  }),
)

const current = computed(() => (state.page ? null : (state.opening ?? state.sessionId)))

const navEl = ref<HTMLElement | null>(null)
const tabEls = new Map<string, HTMLElement>()
const tabAnims = new Map<string, Animation>()

function tabRef(id: string) {
  return (el: unknown) => {
    if (el instanceof HTMLElement) tabEls.set(id, el)
    else {
      tabEls.delete(id)
      tabAnims.get(id)?.cancel()
      tabAnims.delete(id)
    }
  }
}

function prefersReducedMotion(): boolean {
  return typeof matchMedia !== 'undefined' && matchMedia('(prefers-reduced-motion: reduce)').matches
}

function animateTabFrom(id: SessionId, fromX: number): void {
  if (prefersReducedMotion() || Math.abs(fromX) < 0.5) return
  const el = tabEls.get(id)
  if (!el || typeof el.animate !== 'function') return
  tabAnims.get(id)?.cancel()
  const anim = el.animate([{ transform: `translateX(${fromX}px)` }, { transform: 'translateX(0)' }], {
    duration: 160,
    easing: 'cubic-bezier(0.22, 1, 0.36, 1)',
  })
  tabAnims.set(id, anim)
  anim.onfinish = anim.oncancel = () => {
    if (tabAnims.get(id) === anim) tabAnims.delete(id)
  }
}

/** Run a reorder mutation and FLIP-animate the affected tabs into their new slots. */
async function animateReorder(fn: () => void, skipId?: SessionId): Promise<void> {
  const nav = navEl.value
  const before = new Map<SessionId, number>()
  if (nav) {
    const origin = nav.getBoundingClientRect().left + nav.clientLeft - nav.scrollLeft
    for (const [id, el] of tabEls) {
      if (id === skipId) continue
      before.set(id, el.getBoundingClientRect().left - origin)
    }
  }
  fn()
  await nextTick()
  for (const [id, prevLeft] of before) {
    const el = tabEls.get(id)
    if (!el) continue
    tabAnims.get(id)?.cancel()
    animateTabFrom(id, prevLeft - el.offsetLeft)
  }
}

watch(current, (id) => {
  if (!id) return
  void nextTick(() => tabEls.get(id)?.scrollIntoView({ block: 'nearest', inline: 'nearest' }))
})

interface DragState {
  id: SessionId
  pointerId: number
  startIndex: number
  startClientX: number
  grabOffset: number
  offsetX: number
  active: boolean
  lastClientX: number
}

const draggingId = ref<SessionId | null>(null)
let drag: DragState | null = null
let swapping = false
let suppressClick = false
let edgeRaf = 0

function pointerContentX(clientX: number): number {
  const nav = navEl.value
  if (!nav) return 0
  return clientX - nav.getBoundingClientRect().left - nav.clientLeft + nav.scrollLeft
}

function updateDragPosition(): void {
  const d = drag
  const nav = navEl.value
  if (!d?.active || !nav) return
  const el = tabEls.get(d.id)
  const list = open.value
  const at = list.findIndex((s) => s.id === d.id)
  if (!el || at < 0 || !tabs.ids.includes(d.id)) {
    endDrag(false)
    return
  }

  const firstEl = tabEls.get(list[0]!.id)
  const lastEl = tabEls.get(list[list.length - 1]!.id)
  const minLeft = firstEl ? firstEl.offsetLeft : 0
  const maxLeft = lastEl
    ? Math.max(minLeft, lastEl.offsetLeft + lastEl.offsetWidth - el.offsetWidth)
    : minLeft

  const visualLeft = Math.max(minLeft, Math.min(maxLeft, pointerContentX(d.lastClientX) - d.grabOffset))
  const visualRight = visualLeft + el.offsetWidth
  d.offsetX = visualLeft - el.offsetLeft
  el.style.transform = `translateX(${d.offsetX}px)`

  if (swapping) return

  let targetId: SessionId | null = null
  const next = list[at + 1]
  const prev = list[at - 1]
  if (next) {
    const nextEl = tabEls.get(next.id)
    if (nextEl && visualRight > nextEl.offsetLeft + nextEl.offsetWidth / 2) targetId = next.id
  }
  if (!targetId && prev) {
    const prevEl = tabEls.get(prev.id)
    if (prevEl && visualLeft < prevEl.offsetLeft + prevEl.offsetWidth / 2) targetId = prev.id
  }

  if (targetId) {
    const to = tabs.ids.indexOf(targetId)
    if (to < 0) return
    swapping = true
    void animateReorder(() => moveTab(d.id, to), d.id).then(() => {
      swapping = false
      if (drag === d && d.active) updateDragPosition()
    })
  }
}

function stepEdgeScroll(): void {
  edgeRaf = 0
  const d = drag
  const nav = navEl.value
  if (!d?.active || !nav || nav.scrollWidth <= nav.clientWidth) return
  const rect = nav.getBoundingClientRect()
  const distLeft = d.lastClientX - rect.left
  const distRight = rect.right - d.lastClientX
  let delta = 0
  if (distLeft < EDGE_ZONE && nav.scrollLeft > 0) {
    const ratio = Math.min(1, Math.max(0, (EDGE_ZONE - distLeft) / EDGE_ZONE))
    delta = -Math.ceil(ratio * EDGE_MAX_SPEED)
  } else if (distRight < EDGE_ZONE && nav.scrollLeft < nav.scrollWidth - nav.clientWidth) {
    const ratio = Math.min(1, Math.max(0, (EDGE_ZONE - distRight) / EDGE_ZONE))
    delta = Math.ceil(ratio * EDGE_MAX_SPEED)
  }
  if (delta !== 0) {
    nav.scrollLeft += delta
    updateDragPosition()
    edgeRaf = requestAnimationFrame(stepEdgeScroll)
  }
}

function maybeEdgeScroll(): void {
  if (edgeRaf || !drag?.active) return
  const nav = navEl.value
  if (!nav || nav.scrollWidth <= nav.clientWidth) return
  const rect = nav.getBoundingClientRect()
  if (drag.lastClientX - rect.left < EDGE_ZONE || rect.right - drag.lastClientX < EDGE_ZONE) {
    edgeRaf = requestAnimationFrame(stepEdgeScroll)
  }
}

function onDragMove(e: PointerEvent): void {
  const d = drag
  if (!d || e.pointerId !== d.pointerId) return
  d.lastClientX = e.clientX
  if (!d.active) {
    if (Math.abs(e.clientX - d.startClientX) < DRAG_THRESHOLD) return
    d.active = true
    draggingId.value = d.id
    suppressClick = true
    document.body.style.cursor = 'grabbing'
    window.getSelection()?.removeAllRanges()
  }
  updateDragPosition()
  maybeEdgeScroll()
}

function onDragUp(e: PointerEvent): void {
  if (!drag || e.pointerId !== drag.pointerId) return
  endDrag(true)
}

function onDragCancel(e: PointerEvent): void {
  if (!drag || e.pointerId !== drag.pointerId) return
  endDrag(false)
}

function onDragKey(e: KeyboardEvent): void {
  if (!drag?.active || e.key !== 'Escape') return
  e.preventDefault()
  e.stopPropagation()
  endDrag(false)
}

function onDragBlur(): void {
  if (drag) endDrag(true)
}

function detachDragListeners(): void {
  window.removeEventListener('pointermove', onDragMove)
  window.removeEventListener('pointerup', onDragUp)
  window.removeEventListener('pointercancel', onDragCancel)
  window.removeEventListener('keydown', onDragKey, true)
  window.removeEventListener('blur', onDragBlur)
}

function endDrag(commit: boolean): void {
  const d = drag
  if (!d) return
  drag = null
  swapping = false
  detachDragListeners()
  if (edgeRaf) {
    cancelAnimationFrame(edgeRaf)
    edgeRaf = 0
  }
  document.body.style.cursor = ''

  if (!d.active) return
  setTimeout(() => {
    suppressClick = false
  }, 0)

  const el = tabEls.get(d.id)
  if (!commit) {
    void animateReorder(() => {
      draggingId.value = null
      if (el) el.style.transform = ''
      moveTab(d.id, d.startIndex)
    })
    return
  }

  const settleOffset = d.offsetX
  draggingId.value = null
  if (el) el.style.transform = ''
  animateTabFrom(d.id, settleOffset)
}

function onTabPointerDown(e: PointerEvent, id: SessionId): void {
  if (e.button !== 0 || e.pointerType === 'touch') return
  if ((e.target as HTMLElement | null)?.closest('button')) return
  if (open.value.length <= 1) return
  const el = tabEls.get(id)
  if (!el || !navEl.value) return
  const startIndex = tabs.ids.indexOf(id)
  if (startIndex < 0) return

  if (drag) endDrag(true)
  tabAnims.get(id)?.cancel()

  drag = {
    id,
    pointerId: e.pointerId,
    startIndex,
    startClientX: e.clientX,
    grabOffset: pointerContentX(e.clientX) - el.offsetLeft,
    offsetX: 0,
    active: false,
    lastClientX: e.clientX,
  }
  window.addEventListener('pointermove', onDragMove)
  window.addEventListener('pointerup', onDragUp)
  window.addEventListener('pointercancel', onDragCancel)
  window.addEventListener('keydown', onDragKey, true)
  window.addEventListener('blur', onDragBlur)
}

function onTabClick(id: SessionId): void {
  if (suppressClick) {
    suppressClick = false
    return
  }
  if (id !== current.value) void openSession(id)
}

function cycleTab(step: -1 | 1): void {
  const list = open.value
  if (!list.length) return
  const anchor = current.value ?? state.opening ?? state.sessionId
  const at = anchor ? list.findIndex((s) => s.id === anchor) : -1
  const next = at < 0 ? list[step > 0 ? 0 : list.length - 1] : list[(at + step + list.length) % list.length]
  if (next && next.id !== current.value) void openSession(next.id)
}

function shiftTab(step: -1 | 1): void {
  const id = current.value
  if (!id) return
  const list = open.value
  const at = list.findIndex((s) => s.id === id)
  if (at < 0) return
  const target = list[at + step]
  if (!target) return
  const to = tabs.ids.indexOf(target.id)
  if (to < 0) return
  void animateReorder(() => moveTab(id, to)).then(() => {
    tabEls.get(id)?.scrollIntoView({ block: 'nearest', inline: 'nearest' })
  })
}

function onKey(e: KeyboardEvent): void {
  if (e.defaultPrevented || e.isComposing) return
  if (!e.altKey || e.ctrlKey || e.metaKey || !layout.wide) return
  if (document.querySelector('[aria-modal="true"], dialog[open]')) return

  const prev = e.code === 'BracketLeft' || e.code === 'PageUp'
  const next = e.code === 'BracketRight' || e.code === 'PageDown'

  if (e.shiftKey) {
    if ((prev || next) && current.value) {
      e.preventDefault()
      shiftTab(prev ? -1 : 1)
    }
    return
  }

  if (e.code === 'KeyW' && current.value) {
    e.preventDefault()
    closeTab(current.value)
  } else if ((prev || next) && open.value.length) {
    e.preventDefault()
    cycleTab(prev ? -1 : 1)
  } else if (/^Digit[1-9]$/.test(e.code)) {
    const s = open.value[Number(e.code.slice(5)) - 1]
    if (!s) return
    e.preventDefault()
    if (s.id !== current.value) void openSession(s.id)
  }
}

onMounted(() => window.addEventListener('keydown', onKey))
onBeforeUnmount(() => {
  window.removeEventListener('keydown', onKey)
  endDrag(true)
  for (const anim of tabAnims.values()) anim.cancel()
  tabAnims.clear()
})
</script>

<template>
  <nav
    v-if="open.length"
    ref="navEl"
    class="relative flex flex-none items-center gap-0.5 overflow-x-auto border-b border-line-soft px-3 py-1.5 [scrollbar-width:none]"
    :aria-label="t('chat.tabs.label')"
  >
    <div
      v-for="s in open"
      :key="s.id"
      :ref="tabRef(s.id)"
      class="flex min-w-24 flex-[0_1_13rem]"
      :class="draggingId === s.id ? 'relative z-20' : draggingId ? 'pointer-events-none' : ''"
    >
      <Popover :label="t('chat.tabs.menu')" placement="bottom-start" menu role="menu" block>
        <template #trigger="{ toggle }">
          <div
            class="group flex h-7.5 w-full min-w-0 items-center gap-2 rounded-control border pr-1 pl-2.5 text-meta transition-colors duration-150 select-none"
            :class="
              draggingId === s.id
                ? s.id === current
                  ? 'cursor-grabbing border-line bg-surface-2 font-semibold text-ink shadow-card'
                  : 'cursor-grabbing border-line bg-surface text-ink shadow-card'
                : s.id === current
                  ? 'cursor-pointer border-line bg-surface-2 font-semibold text-ink shadow-soft'
                  : 'cursor-pointer border-transparent text-ink-2 hover:bg-surface-2/60 hover:text-ink'
            "
            :title="s.title || t('common.untitled')"
            :aria-current="s.id === current ? 'page' : undefined"
            @pointerdown="onTabPointerDown($event, s.id)"
            @click="onTabClick(s.id)"
            @dblclick="keepTab(s.id)"
            @auxclick.prevent="$event.button === 1 && closeTab(s.id)"
            @mousedown.middle.prevent
            @contextmenu.prevent="toggle"
          >
            <SessionDot :session="s" />
            <Icon v-if="s.ephemeral" name="ephemeral" :size="13" class="flex-none text-brand-strong" />
            <span class="min-w-0 flex-1 truncate" :class="s.id === tabs.preview && 'italic'">{{
              s.title || (s.ephemeral ? t('chat.header.ephemeral') : t('common.untitled'))
            }}</span>
            <button
              type="button"
              class="icon-btn size-5 flex-none"
              :class="s.id === current ? '' : 'pointer-fine:opacity-0 pointer-fine:group-hover:opacity-100'"
              :title="s.id === current ? `${t('chat.tabs.close')} (${closeKey})` : t('chat.tabs.close')"
              :aria-label="t('chat.tabs.close')"
              @click.stop="closeTab(s.id)"
            >
              <Icon name="close" :size="11" />
            </button>
          </div>
        </template>
        <template #default="{ close }">
          <button
            v-if="s.ephemeral"
            type="button"
            role="menuitem"
            class="menu-item"
            @click="(close(), persistSession(s.id))"
          >
            {{ t('chat.header.persistEphemeral') }}
          </button>
          <button
            v-if="!s.ephemeral && !isUnseen(s)"
            type="button"
            role="menuitem"
            class="menu-item"
            @click="(close(), markUnread(s.id))"
          >
            {{ t('chat.tabs.markUnread') }}
          </button>
          <button type="button" role="menuitem" class="menu-item" @click="(close(), closeTab(s.id))">
            <span class="flex-1">{{ t('chat.tabs.close') }}</span>
            <kbd v-if="s.id === current" class="font-mono text-micro text-ink-3">{{ closeKey }}</kbd>
          </button>
          <button type="button" role="menuitem" class="menu-item" @click="(close(), closeOtherTabs(s.id))">
            {{ t('chat.tabs.closeOthers') }}
          </button>
          <button type="button" role="menuitem" class="menu-item" @click="(close(), closeSettledTabs())">
            {{ t('chat.tabs.closeSettled') }}
          </button>
        </template>
      </Popover>
    </div>
    <button
      type="button"
      class="icon-btn ml-0.5 size-7 flex-none"
      :title="t('chat.sidebar.newSession')"
      :aria-label="t('chat.sidebar.newSession')"
      @click="goHome"
    >
      <Icon name="plus" :size="14" />
    </button>
  </nav>
</template>
