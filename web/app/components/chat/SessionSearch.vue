<script setup lang="ts">
// Find a session, project or assistant (Ctrl/⌘+K, or the sidebar's search):
// before anything is typed, the sessions that need the user and the ones
// opened lately; then the projects and assistants whose name (or project
// description) matches, the sessions whose title, project or assistant does, and below them the
// ones whose messages do (the server's full-text index, a snippet each).
// Picking a message hit opens its session at that message.
import fuzzysort, { type Result as FuzzyResult } from 'fuzzysort'
import { computed, nextTick, onBeforeUnmount, onMounted, ref, watch } from 'vue'
import { t } from '../../i18n'
import { rumu } from '../../lib/api'
import { assistantCat } from '../../lib/assistantFace'
import { layout } from '../../lib/layout'
import {
  allSessions,
  compatible,
  machineLabel,
  machines,
  multiMachine,
  namesOf,
  switchMachine,
  type MachineName,
  type MachineSession,
} from '../../lib/machines'
import { needsYou, openSession, startSessionIn, state } from '../../lib/store'
import { tabs } from '../../lib/state/tabs'
import { focusTarget, sidebarTarget, toast } from '../../lib/state/ui'
import type { Assistant, Project } from '../../lib/types'
import Icon from '../ui/Icon.vue'
import Modal from '../ui/Modal.vue'
import SessionDot from '../ui/SessionDot.vue'
import ProjectSeal from '../brand/ProjectSeal.vue'
import AssistantAvatar from '../brand/AssistantAvatar.vue'

type HitMatch = 'phrase' | 'words' | 'part'

interface Hit {
  session: string
  node: string
  at?: number
  snippet: string
  /** what of the query matched, to mark in the snippet (an older machine
   *  does not say) */
  terms?: string[]
  /** how well the node matched (an older machine does not say) */
  match?: HitMatch
}

const MATCH_TIER: Record<HitMatch, number> = { part: 0, words: 1, phrase: 2 }
const MESSAGE_LIMIT = 12

/** Match tier of a message hit: explicit from the server, or inferred from
 *  `terms` for an older machine that does not send `match`. */
function hitTier(hit: Hit, queryWords: string[]): number {
  if (hit.match && hit.match in MATCH_TIER) return MATCH_TIER[hit.match]
  const terms = hit.terms
  if (!terms?.length || !queryWords.length) return 0
  if (terms.length === 1 && terms[0] === queryWords.join(' ')) return 2
  if (terms.length === queryWords.length && terms.every((term, i) => term === queryWords[i])) return 1
  return 0
}

/** Merge message hits from every machine into one deterministic order,
 *  independent of which machine is shown: whole query first, then all words,
 *  then partial matches (more matched units first); ties newest first, then
 *  by session and node id. */
function mergeHits(hits: Hit[], queryWords: string[]): Hit[] {
  return [...hits].sort((a, b) => {
    const ta = hitTier(a, queryWords)
    const tb = hitTier(b, queryWords)
    if (ta !== tb) return tb - ta
    if (ta === 0) {
      const ca = a.terms?.length ?? 0
      const cb = b.terms?.length ?? 0
      if (ca !== cb) return cb - ca
    }
    const da = (b.at ?? 0) - (a.at ?? 0)
    if (da !== 0) return da
    return a.session.localeCompare(b.session) || a.node.localeCompare(b.node)
  })
}

/** A session (with a message hit: the node to open at, and the text
 *  around the match), or a project or assistant to start a session with. */
type Item =
  | { kind: 'session'; s: MachineSession; hit?: Hit }
  | { kind: 'project'; p: Project; machine: MachineName }
  | { kind: 'assistant'; a: Assistant; machine: MachineName }

const session = (s: MachineSession, hit?: Hit): Item => ({ kind: 'session', s, hit })

function keyOf(item: Item): string {
  return item.kind === 'session'
    ? item.s.id
    : `${item.machine}/${item.kind === 'project' ? item.p.id : item.a.id}`
}

/** Every machine the search reaches, in a deterministic order independent of
 *  the currently shown machine. */
const reached = computed<MachineName[]>(() => {
  if (!machines.all.length) return ['']
  return machines.all
    .filter((m) => (m.connected || m.name === '') && compatible(m))
    .map((m) => m.name)
    .sort((a, b) => machineLabel(a).localeCompare(machineLabel(b)) || a.localeCompare(b))
})

const query = ref('')
const picked = ref(0)
const input = ref<HTMLInputElement | null>(null)
const found = ref<{ q: string; hits: Hit[] } | null>(null)

const sessions = computed(() =>
  allSessions(state.sessions).sort((a, b) => b.touched_at - a.touched_at || a.id.localeCompare(b.id)),
)
const byId = computed(() => new Map(sessions.value.map((s) => [s.id, s])))

function projectOf(s: MachineSession) {
  return s.project ? (namesOf(s.machine).projects.find((p) => p.id === s.project) ?? null) : null
}

function assistantName(s: MachineSession): string {
  return namesOf(s.machine).assistants.find((a) => a.id === s.assistant)?.name ?? ''
}

/** What is typed, in words: every word must match some field. */
const words = computed(() => query.value.toLowerCase().split(/\s+/).filter(Boolean))

interface MatchField {
  text: string | undefined
  /** Accept any fuzzy subsequence (short names: `expbp` → `expbenchplus`);
   *  otherwise require a strong fuzzy match (initials / tight run) or a plain
   *  substring so matches buried in long CJK titles/descriptions still hit
   *  without pulling in scattered noise. */
  loose: boolean
  /** Higher beats lower (e.g. a name hit always ranks above a description hit). */
  tier: number
}

interface Rank {
  tier: number
  score: number
}

function matchWord(word: string, text: string | undefined, loose: boolean): FuzzyResult | null {
  if (!text) return null
  const r = fuzzysort.single(word, text)
  if (!r) return null
  return loose || r.score >= 0.5 || text.toLowerCase().includes(word) ? r : null
}

function matchFields(terms: string[], fields: readonly MatchField[]): Rank | null {
  let minTier = Infinity
  let scoreSum = 0
  for (const w of terms) {
    let bestTier = -1
    let bestScore = 0
    for (const f of fields) {
      const r = matchWord(w, f.text, f.loose)
      if (!r) continue
      if (f.tier > bestTier || (f.tier === bestTier && r.score > bestScore)) {
        bestTier = f.tier
        bestScore = r.score
      }
    }
    if (bestTier < 0) return null
    if (bestTier < minTier) minTier = bestTier
    scoreSum += bestScore
  }
  return { tier: minTier, score: scoreSum / terms.length }
}

function rankTop<T>(
  items: readonly T[],
  terms: string[],
  fieldsOf: (item: T) => readonly MatchField[],
  limit: number,
): T[] {
  const hits: { item: T; rank: Rank }[] = []
  for (const item of items) {
    const rank = matchFields(terms, fieldsOf(item))
    if (rank) hits.push({ item, rank })
  }
  hits.sort((a, b) => b.rank.tier - a.rank.tier || b.rank.score - a.rank.score)
  return hits.slice(0, limit).map((h) => h.item)
}

const sections = computed<{ title: string; items: Item[] }[]>(() => {
  const q = query.value.trim()
  const others = (s: MachineSession) => s.id !== state.sessionId
  if (!q) {
    const needing = sessions.value.filter((s) => others(s) && needsYou(s)).slice(0, 5)
    const shown = new Set(needing.map((s) => s.id))
    const recent = tabs.recent
      .flatMap((id) => {
        const s = byId.value.get(id)
        return s && others(s) && !shown.has(id) ? [s] : []
      })
      .slice(0, 8)
    return [
      { title: t('chat.sidebar.attention'), items: needing.map((s) => session(s)) },
      { title: t('chat.search.recent'), items: recent.map((s) => session(s)) },
    ].filter((sec) => sec.items.length)
  }
  const projects: Item[] = rankTop(
    reached.value.flatMap((machine) => namesOf(machine).projects.map((p) => ({ p, machine }))),
    words.value,
    ({ p }) => [
      { text: p.name, loose: true, tier: 1 },
      { text: p.description, loose: false, tier: 0 },
    ],
    4,
  ).map(({ p, machine }) => ({ kind: 'project', p, machine }))
  const assistants: Item[] = rankTop(
    reached.value.flatMap((machine) => namesOf(machine).assistants.map((a) => ({ a, machine }))),
    words.value,
    ({ a }) => [{ text: a.name, loose: true, tier: 1 }],
    4,
  ).map(({ a, machine }) => ({ kind: 'assistant', a, machine }))
  const named = rankTop(
    sessions.value,
    words.value,
    (s) => [
      { text: s.title, loose: false, tier: 1 },
      { text: projectOf(s)?.name, loose: true, tier: 0 },
      { text: assistantName(s), loose: true, tier: 0 },
    ],
    8,
  )
  const shown = new Set(named.map((s) => s.id))
  const hits = found.value?.q === q ? found.value.hits : []
  const said = hits
    .flatMap((hit) => {
      const s = byId.value.get(hit.session)
      return s && !shown.has(s.id) ? [session(s, hit)] : []
    })
    .slice(0, MESSAGE_LIMIT)
  return [
    { title: t('projects.title'), items: projects },
    { title: t('assistants.title'), items: assistants },
    { title: t('chat.search.sessions'), items: named.map((s) => session(s)) },
    { title: t('chat.search.messages'), items: said },
  ].filter((sec) => sec.items.length)
})

const flat = computed(() => sections.value.flatMap((sec) => sec.items))

/** Fuzzy match highlights in a name, description or title, merging hits across words. */
function markedFuzzy(text: string, terms: string[], loose: boolean): { text: string; hit: boolean }[] {
  if (!terms.length || !text) return [{ text, hit: false }]
  const hits = new Set<number>()
  for (const w of terms) {
    const r = matchWord(w, text, loose)
    if (r) for (const idx of r.indexes) hits.add(idx)
  }
  if (!hits.size) return [{ text, hit: false }]
  const out: { text: string; hit: boolean }[] = []
  let start = 0
  let cur = hits.has(0)
  for (let i = 1; i < text.length; i++) {
    const h = hits.has(i)
    if (h !== cur) {
      out.push({ text: text.slice(start, i), hit: cur })
      start = i
      cur = h
    }
  }
  out.push({ text: text.slice(start), hit: cur })
  return out
}

/** The match in a message snippet, in pieces to mark. */
function marked(text: string, terms: string[]): { text: string; hit: boolean }[] {
  if (!terms.length) return [{ text, hit: false }]
  const out: { text: string; hit: boolean }[] = []
  const lower = text.toLowerCase()
  let i = 0
  while (i < text.length) {
    let at = -1
    let len = 0
    for (const w of terms) {
      const j = lower.indexOf(w, i)
      if (j >= 0 && (at < 0 || j < at)) [at, len] = [j, w.length]
    }
    if (at < 0) break
    if (at > i) out.push({ text: text.slice(i, at), hit: false })
    out.push({ text: text.slice(at, at + len), hit: true })
    i = at + len
  }
  if (i < text.length) out.push({ text: text.slice(i), hit: false })
  return out
}

let timer: ReturnType<typeof setTimeout> | undefined

watch(query, (q) => {
  picked.value = 0
  clearTimeout(timer)
  const text = q.trim()
  if (!text) return
  timer = setTimeout(async () => {
    try {
      // Each machine indexes its own sessions: ask them all and merge by match
      // quality and time, regardless of which machine is shown.
      const all = await Promise.allSettled(
        reached.value.map((m) =>
          rumu.request<{ hits: Hit[] }>('session.search', { query: text, limit: MESSAGE_LIMIT }, m),
        ),
      )
      const ok = all.flatMap((r) => (r.status === 'fulfilled' ? [r.value] : []))
      const failed = all.find((r): r is PromiseRejectedResult => r.status === 'rejected')
      if (!ok.length && failed) throw failed.reason
      if (query.value.trim() === text) {
        const queryWords = text.toLowerCase().split(/\s+/).filter(Boolean)
        found.value = {
          q: text,
          hits: mergeHits(
            ok.flatMap((r) => r.hits),
            queryWords,
          ),
        }
      }
    } catch (err) {
      toast('error', t('errors.searchSessions'), (err as Error).message)
    }
  }, 150)
})

watch(
  () => layout.searchOpen,
  (open) => {
    if (!open) return
    query.value = ''
    found.value = null
    picked.value = 0
    void nextTick(() => input.value?.focus())
  },
)

function close(): void {
  layout.searchOpen = false
}

function pick(item: Item | undefined): void {
  if (!item) return
  close()
  layout.sidebarOpen = false
  if (item.kind !== 'session') {
    // a new session with it, on its machine (as the sidebar's + does)
    void switchMachine(item.machine).then(() => {
      if (item.kind === 'project') startSessionIn(item.p.id)
      else startSessionIn(null, item.a.id)
      sidebarTarget.value = { group: item.kind === 'project' ? item.p.id : item.a.id, machine: item.machine }
    })
    return
  }
  const { id } = item.s
  if (item.hit) focusTarget.value = { session: id, node: item.hit.node }
  void openSession(id).then((ok) => {
    if (ok) sidebarTarget.value = { session: id }
  })
}

function onKey(e: KeyboardEvent): void {
  if (e.isComposing) return
  const n = flat.value.length
  if (e.key === 'ArrowDown' && n) {
    e.preventDefault()
    picked.value = (picked.value + 1) % n
  } else if (e.key === 'ArrowUp' && n) {
    e.preventDefault()
    picked.value = (picked.value - 1 + n) % n
  } else if (e.key === 'Enter') {
    e.preventDefault()
    pick(flat.value[picked.value])
  } else if (e.key === 'Escape') {
    e.preventDefault()
    e.stopPropagation()
    close()
  }
}

/** Keep the picked row in view as the arrows move it. */
const list = ref<HTMLElement | null>(null)
watch(picked, (i) =>
  nextTick(() => list.value?.querySelector(`[data-i="${i}"]`)?.scrollIntoView({ block: 'nearest' })),
)

function onGlobalKey(e: KeyboardEvent): void {
  if ((e.ctrlKey || e.metaKey) && !e.altKey && !e.shiftKey && e.key.toLowerCase() === 'k') {
    e.preventDefault()
    layout.searchOpen = !layout.searchOpen
  }
}

onMounted(() => window.addEventListener('keydown', onGlobalKey))
onBeforeUnmount(() => {
  window.removeEventListener('keydown', onGlobalKey)
  clearTimeout(timer)
})

/** An item's place in the flat list (what the arrows move through). */
function indexOf(item: Item): number {
  return flat.value.indexOf(item)
}
</script>

<template>
  <Modal
    :open="layout.searchOpen"
    :label="t('chat.search.label')"
    :z="56"
    wrapper-class="items-start! px-3 pt-[12vh]"
    panel-class="w-[min(40rem,100%)] max-h-[70vh] rounded-sheet ring-1 ring-line"
    @close="close"
  >
    <div class="flex flex-none items-center gap-2.5 border-b border-line-soft px-4">
      <Icon name="search" :size="16" class="flex-none text-ink-3" />
      <input
        ref="input"
        v-model="query"
        type="text"
        class="min-w-0 flex-1 rounded-none border-0 bg-transparent px-0 py-3.5 text-message text-ink shadow-none outline-none placeholder:text-ink-3"
        :placeholder="t('chat.search.placeholder')"
        autocomplete="off"
        spellcheck="false"
        @keydown="onKey"
      />
    </div>
    <div ref="list" class="min-h-0 flex-1 overflow-y-auto p-1.5">
      <template v-for="sec in sections" :key="sec.title">
        <p class="px-2.5 pt-2 pb-1 text-micro font-bold text-ink-3">{{ sec.title }}</p>
        <button
          v-for="item in sec.items"
          :key="sec.title + keyOf(item)"
          type="button"
          :data-i="indexOf(item)"
          class="flex w-full min-w-0 flex-col gap-0.5 rounded-control px-2.5 py-2 text-left text-secondary"
          :class="indexOf(item) === picked ? 'bg-surface-2 text-ink' : 'text-ink-2'"
          @mousemove="picked = indexOf(item)"
          @click="pick(item)"
        >
          <span v-if="item.kind !== 'session'" class="flex w-full min-w-0 items-center gap-2">
            <ProjectSeal v-if="item.kind === 'project'" :project="item.p" :size="14" class="flex-none" />
            <AssistantAvatar
              v-else
              :id="item.a.id"
              :cat="assistantCat(item.a)"
              :size="14"
              class="flex-none"
            />
            <span class="flex-none truncate">
              <template
                v-for="(part, k) in markedFuzzy(
                  item.kind === 'project' ? item.p.name : item.a.name,
                  words,
                  true,
                )"
                :key="k"
              >
                <mark v-if="part.hit" class="rounded-[3px] bg-brand-soft text-brand-strong">{{
                  part.text
                }}</mark>
                <template v-else>{{ part.text }}</template>
              </template>
            </span>
            <span
              v-if="multiMachine"
              class="order-last inline-flex flex-none items-center gap-1 text-micro text-ink-3"
            >
              <Icon name="machine" :size="11" />{{ machineLabel(item.machine) }}
            </span>
            <span
              v-if="item.kind === 'project' && item.p.description"
              class="min-w-0 flex-1 truncate text-meta text-ink-3"
            >
              <template v-for="(part, k) in markedFuzzy(item.p.description, words, false)" :key="k">
                <mark v-if="part.hit" class="rounded-[3px] bg-brand-soft text-brand-strong">{{
                  part.text
                }}</mark>
                <template v-else>{{ part.text }}</template>
              </template>
            </span>
          </span>
          <span v-else class="flex w-full min-w-0 items-center gap-2">
            <span class="flex size-2 flex-none items-center justify-center">
              <SessionDot :session="item.s" />
            </span>
            <span class="min-w-0 flex-1 truncate">
              <template
                v-for="(part, k) in markedFuzzy(item.s.title || t('common.untitled'), words, false)"
                :key="k"
              >
                <mark v-if="part.hit" class="rounded-[3px] bg-brand-soft text-brand-strong">{{
                  part.text
                }}</mark>
                <template v-else>{{ part.text }}</template>
              </template>
            </span>
            <span
              v-if="projectOf(item.s)"
              class="inline-flex max-w-[10rem] flex-none items-center gap-1 text-micro text-ink-3"
            >
              <ProjectSeal :project="projectOf(item.s)!" :size="12" />
              <span class="truncate">
                <template v-for="(part, k) in markedFuzzy(projectOf(item.s)!.name, words, true)" :key="k">
                  <mark v-if="part.hit" class="rounded-[3px] bg-brand-soft text-brand-strong">{{
                    part.text
                  }}</mark>
                  <template v-else>{{ part.text }}</template>
                </template>
              </span>
            </span>
          </span>
          <span
            v-if="item.kind === 'session' && item.hit?.snippet"
            class="truncate pl-4 text-meta text-ink-3"
          >
            <template v-for="(part, k) in marked(item.hit.snippet, item.hit.terms ?? words)" :key="k">
              <mark v-if="part.hit" class="rounded-[3px] bg-brand-soft text-brand-strong">{{
                part.text
              }}</mark>
              <template v-else>{{ part.text }}</template>
            </template>
          </span>
        </button>
      </template>
      <p v-if="!flat.length" class="py-8 text-center text-meta text-ink-3">
        {{ query.trim() ? t('chat.search.none') : t('chat.search.empty') }}
      </p>
    </div>
  </Modal>
</template>
