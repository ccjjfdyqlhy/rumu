<script setup lang="ts">
// Center column, the one paper sheet on the canvas: the shell around the
// open session's view. On wide screens the open sessions run as tabs along
// its top edge (SessionTabs) and say which one is in view; below lg the
// header carries the session's title instead. Under
// them, the view tabs and, beside them, who the session runs as (wide) and
// the project it is in. The composer card sits at the foot (BranchChat); the
// view between them is the
// conversation (ConversationView), the raw trajectory (TraceView), its usage
// statistics (StatsView) or its sub-agents as a diagram (BranchGraph). The
// content column is capped at --col-max (main.css), centered. On phones and
// in portrait the sheet drops its card edges and becomes the page (main.css).
//
// Beside the conversation, under the tabs, the open session's side pane:
// an artifact, a sub-agent, a background task's output or a plugin's panel.
// At xl it is the sheet's right half, behind a rule, so the tabs above span
// both (they switch the pane with the session); below xl it rises over the
// desk as a sheet of its own. The column eases open and shut (fr tracks
// interpolate) instead of snapping the conversation to half its width, and
// the sheet clips the pane while it slides in (motion.ts, SIDE_SHEET).
//
// The landing page picks the new session's assistant and project in a row of
// their own above the composer. On a phone the composer sits at the foot of
// the page, where it stays once the session opens; wider, the hero and the
// composer are centered together.
import { computed } from 'vue'
import { t } from '../../i18n'
import { assistantCat } from '../../lib/assistantFace'
import {
  chooseLandingEphemeral,
  closeTab,
  connected,
  isBusy,
  landingEphemeral,
  persistSession,
  state,
} from '../../lib/store'
import { layout, toggleSidebar } from '../../lib/layout'
import { openArtifact } from '../../lib/artifacts'
import { allSessions, machineLabel, machineOf, multiMachine, namesOf } from '../../lib/machines'
import { openPanelOf } from '../../lib/plugins'
import { SIDE_SHEET } from '../../lib/motion'
import { openPage } from '../../lib/router'
import BranchChat from './BranchChat.vue'
import CardDrawer from './CardDrawer.vue'
import Composer from './Composer.vue'
import ConversationView from './ConversationView.vue'
import TraceView from './TraceView.vue'
import StatsView from './StatsView.vue'
import BranchGraph from './BranchGraph.vue'
import ViewTabs from './ViewTabs.vue'
import Welcome from './Welcome.vue'
import SessionPickers from './SessionPickers.vue'
import SessionProject from './SessionProject.vue'
import SessionTabs from './SessionTabs.vue'
import AgentPanel from './AgentPanel.vue'
import ArtifactPanel from './ArtifactPanel.vue'
import TaskOutputPanel from './TaskOutputPanel.vue'
import PluginPanel from '../plugins/PluginPanel.vue'
import AssistantAvatar from '../brand/AssistantAvatar.vue'
import RumuMark from '../brand/RumuMark.vue'
import Icon from '../ui/Icon.vue'
import Popover from '../ui/Popover.vue'

/** The side pane's place: an overlay below xl, the sheet's right half at xl,
 *  where its header lines up with the view tabs' row (lg:h-9.75 + its rule). */
const SIDE =
  'fixed inset-2 z-45 shadow-pop sm:inset-3 xl:static xl:z-auto xl:rounded-none xl:border-l xl:border-line-soft xl:shadow-none xl:[&>header]:h-10 xl:[&>header]:min-h-0'

/** What the side pane shows, if anything: an artifact first, then a
 *  sub-agent, a background task's output, a plugin's panel. */
const side = computed(() => {
  if (state.loadingSession) return null
  if (state.sessionId && openArtifact.value) return 'artifact'
  if (state.agentView && state.branches[state.agentView]) return 'agent'
  if (state.taskDetail && state.tasks[state.taskDetail]) return 'task'
  if (state.sessionId && openPanelOf()) return 'plugin'
  return null
})

/** The session the header describes: once the sheet has switched into its
 *  loading state, show the incoming session's own metadata rather than the
 *  one being left. */
const headerSession = computed(() => {
  if (state.loadingSession && state.opening) {
    return (
      allSessions(state.sessions).find((s) => s.id === state.opening) ??
      state.ephemeralSessions.find((s) => s.id === state.opening) ??
      null
    )
  }
  return state.session
})

const headerSessionId = computed(() =>
  state.loadingSession && state.opening ? state.opening : state.sessionId,
)

const showHeader = computed(() => !!(state.sessionId || (state.loadingSession && headerSession.value)))

/** The shown session's assistant, resolved against its own machine's roster
 *  so switching machines never turns the chip into a raw id. */
const scope = computed(() => {
  const s = headerSession.value
  if (!s) return null
  const m = machineOf(s.id)
  const roster = m !== undefined ? namesOf(m).assistants : state.assistants
  const assistant =
    roster.find((a) => a.id === s.assistant) ?? state.assistants.find((a) => a.id === s.assistant)
  return {
    assistant: s.assistant,
    assistantName: assistant?.name ?? s.assistant.slice(0, 8),
    cat: assistantCat(assistant ?? { id: s.assistant }),
  }
})

/** The machine a cross-machine load is fetching from (multi-machine only). */
const loadingMachine = computed(() => {
  if (!multiMachine.value || !state.opening) return null
  const m = machineOf(state.opening)
  return m !== undefined ? machineLabel(m) : null
})
</script>

<template>
  <section
    class="sheet m-2 flex min-h-0 min-w-0 flex-col overflow-hidden rounded-sheet bg-surface sm:m-3 lg:mx-0 lg:my-4"
  >
    <!-- wide: the open sessions as tabs, in place of the title row -->
    <SessionTabs class="max-lg:hidden" />
    <!-- the conversation and, at xl, the side pane beside it -->
    <div
      class="flex min-h-0 flex-1 flex-col xl:grid xl:grid-rows-[minmax(0,1fr)] xl:overflow-x-clip xl:transition-[grid-template-columns] xl:duration-350 xl:ease-in-out"
      :class="
        side ? 'xl:grid-cols-[minmax(0,1fr)_minmax(0,1fr)]' : 'xl:grid-cols-[minmax(0,1fr)_minmax(0,0fr)]'
      "
    >
      <div class="flex min-h-0 min-w-0 flex-1 flex-col">
        <header
          class="flex-none"
          :class="showHeader ? 'border-b border-line-soft px-4 sm:px-6' : 'px-4 lg:px-3'"
        >
          <div
            class="flex items-center gap-2"
            :class="showHeader ? 'min-h-14 lg:hidden' : 'min-h-16 lg:min-h-0 lg:pt-3'"
          >
            <!-- the sessions sidebar is a drawer below lg -->
            <button
              class="icon-btn -ml-1.5 size-8 flex-none lg:hidden"
              :title="t('chat.header.sessions')"
              :aria-label="t('chat.header.openSessions')"
              :aria-expanded="layout.sidebarOpen"
              @click="toggleSidebar"
            >
              <Icon name="menu" :size="16" />
            </button>
            <Transition
              mode="out-in"
              enter-active-class="transition duration-300 ease-soft"
              enter-from-class="translate-y-1 opacity-0"
              leave-active-class="transition duration-150"
              leave-to-class="opacity-0"
            >
              <span
                :key="headerSessionId ?? ''"
                class="min-w-0 truncate text-title font-bold lg:hidden"
                :title="headerSession?.title"
              >
                {{ headerSession?.title || (headerSessionId ? t('common.untitled') : '') }}
              </span>
            </Transition>
            <span class="ml-auto flex min-w-0 flex-none items-center gap-2">
              <button
                v-if="!showHeader && !state.booting"
                type="button"
                class="inline-flex h-7 items-center gap-1.5 rounded-full px-2.5 text-meta font-semibold transition-colors"
                :class="
                  landingEphemeral
                    ? 'bg-brand-soft text-brand-strong'
                    : 'text-ink-3 hover:bg-surface-2 hover:text-ink'
                "
                :aria-pressed="landingEphemeral"
                @click="chooseLandingEphemeral(!landingEphemeral)"
              >
                <Icon name="ephemeral" :size="14" />
                <span>{{ t('chat.newSession.ephemeral') }}</span>
              </button>
              <Transition
                enter-active-class="transition duration-200 ease-soft"
                enter-from-class="translate-x-1 opacity-0"
                leave-active-class="transition duration-200"
                leave-to-class="opacity-0"
              >
                <span
                  v-if="isBusy && !state.loadingSession"
                  class="mr-1 inline-flex items-center gap-2 text-micro font-semibold text-brand-strong lg:hidden"
                >
                  <span class="dot-live size-1.5 rounded-full bg-brand" />
                  <span class="hidden sm:inline">{{ t('chat.header.running') }}</span>
                </span>
              </Transition>
            </span>
          </div>
          <div
            v-if="showHeader"
            class="flex gap-4 transition-opacity duration-150 lg:h-9.75 lg:items-end"
            :class="state.loadingSession && 'pointer-events-none opacity-60'"
          >
            <ViewTabs class="flex-none" />
            <span class="ml-auto flex min-w-0 items-center gap-1.5 pb-1.5">
              <Popover
                v-if="headerSession?.ephemeral"
                :label="t('chat.header.ephemeral')"
                placement="bottom-end"
                menu
                role="menu"
              >
                <template #trigger="{ open, toggle }">
                  <button
                    type="button"
                    class="inline-flex h-6 flex-none items-center gap-1 rounded-full bg-brand-soft pr-1.5 pl-2 text-meta font-semibold text-brand-strong transition-colors hover:bg-brand/15"
                    :aria-expanded="open"
                    @click="toggle"
                  >
                    <Icon name="ephemeral" :size="13" />
                    <span>{{ t('chat.header.ephemeral') }}</span>
                    <Icon name="down" :size="11" />
                  </button>
                </template>
                <template #default="{ close }">
                  <button
                    type="button"
                    role="menuitem"
                    class="menu-item"
                    @click="(close(), headerSessionId && persistSession(headerSessionId))"
                  >
                    {{ t('chat.header.persistEphemeral') }}
                  </button>
                  <button
                    type="button"
                    role="menuitem"
                    class="menu-item-danger"
                    @click="(close(), headerSessionId && closeTab(headerSessionId))"
                  >
                    {{ t('chat.header.endEphemeral') }}
                  </button>
                </template>
              </Popover>
              <!-- wide, the title row is gone: who the session runs as sits here -->
              <button
                v-if="scope"
                type="button"
                class="scope-tag max-lg:hidden"
                :title="scope.assistantName"
                @click="openPage('assistants', scope.assistant)"
              >
                <AssistantAvatar :id="scope.assistant" :cat="scope.cat" :size="14" />
                <span class="truncate">{{ scope.assistantName }}</span>
              </button>
              <SessionProject />
            </span>
          </div>
        </header>

        <Transition
          mode="out-in"
          enter-active-class="transition duration-300 ease-soft"
          enter-from-class="translate-y-2 opacity-0"
          leave-active-class="pointer-events-none transition duration-150 ease-soft"
          leave-to-class="-translate-y-1 opacity-0"
        >
          <!-- landing: the composer is the one thing to touch -->
          <div
            v-if="!state.sessionId && !state.booting && !state.loadingSession"
            key="landing"
            class="flex min-h-0 flex-1 flex-col items-center overflow-y-auto px-3 pt-1 pb-3 sm:justify-center sm:px-4 sm:pb-10"
          >
            <div class="flex w-full max-w-[var(--col-max)] flex-1 flex-col sm:flex-none">
              <Welcome class="my-auto sm:my-0" />
              <div class="mt-8 mb-2 flex min-w-0 items-center gap-1.5 px-1.5">
                <SessionPickers />
              </div>
              <Composer />
            </div>
          </div>

          <!-- booting straight into a session (a refresh on `/s/<id>`) or
           switching into one across machines / over a slow link: hold the
           sheet with a quietly breathing wordmark rather than leaving the
           previous session around with mismatched scope -->
          <div
            v-else-if="!state.sessionId || state.loadingSession"
            key="loading"
            class="flex min-h-0 flex-1 flex-col items-center justify-center gap-3"
          >
            <RumuMark :height="30" live :offline="!connected" />
            <span v-if="loadingMachine" class="inline-flex items-center gap-1.5 text-meta text-ink-3">
              <Icon name="machine" :size="13" />
              <span>{{ loadingMachine }}</span>
              <span v-if="!connected">· {{ t('chat.sidebar.machineOffline') }}</span>
            </span>
          </div>

          <!-- the open session: its view + the composer at the foot of the sheet -->
          <BranchChat v-else key="chat">
            <template #default="{ composerOf }">
              <!-- a view switch: the new view settles in, the old one goes at once -->
              <Transition
                enter-active-class="transition-[opacity,translate] duration-300 ease-soft"
                enter-from-class="translate-y-1.5 opacity-0"
              >
                <ConversationView v-if="state.view === 'chat'" :composer-of="composerOf" />
                <TraceView v-else-if="state.view === 'trace'" />
                <StatsView v-else-if="state.view === 'stats'" />
                <BranchGraph v-else />
              </Transition>
            </template>
          </BranchChat>
        </Transition>
      </div>
      <Transition v-bind="SIDE_SHEET">
        <ArtifactPanel v-if="side === 'artifact'" key="artifact" :class="SIDE" />
        <AgentPanel v-else-if="side === 'agent'" key="agent" :class="SIDE" />
        <TaskOutputPanel v-else-if="side === 'task'" key="task" :class="SIDE" />
        <PluginPanel v-else-if="side === 'plugin'" key="plugin" :class="SIDE" />
      </Transition>
    </div>

    <CardDrawer />
  </section>
</template>
