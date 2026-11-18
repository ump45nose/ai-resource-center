import { routableModels } from "./channel-health.mjs";
import { randomUUID } from "node:crypto";
import { digest, same } from "./canonical.mjs";
import {
  channelType,
  headerOverride,
  passthroughSetting,
  findByTag,
} from "./newapi-channel.mjs";
import { withoutSecrets } from "./redaction.mjs";
import { canonicalApi } from "./domain.mjs";
import { Problem, publicValue, errorMessage } from "./errors.mjs";
import {
  usageOf,
  archiveOf,
  isRemoved,
  isInternal,
  channelHeaders,
  tagsOf,
  gatewayBlock,
} from "./channel-rules.mjs";
import {
  verified,
  entitlement,
  policies,
  autoManaged,
} from "./maintenance-policy.mjs";
import { bookmarkPlan } from "./bookmarks.mjs";
import { NotionMirror } from "./notion-mirror.mjs";

const targetNames = {
  newapi: "New API",
  "all-api-hub": "All API Hub",
  sillytavern: "酒馆插件",
  notion: "Notion",
  "chrome-bookmarks": "Chrome 书签",
};
const now = () => new Date().toISOString();
const hubOptional = ["automaticExecutionEnabled", "disabled"];
const hubOwnsField = (payload, field) =>
  !hubOptional.includes(field) || payload?.[field] != null;
// An applied receipt may leave out fields it took as delivered; they keep the delivered value.
const hubReported = (snapshot, payload, field) =>
  (
    hubOptional.includes(field)
      ? snapshot[field] != null
      : Object.hasOwn(snapshot, field)
  )
    ? snapshot[field]
    : payload?.[field];
// The resolved entry URL may be a native default, not a saved custom setting.
const hubConfiguration = (observation, previous = {}) => ({
  ...previous,
  name: observation.siteName,
  disabled: observation.enabled === false,
  automaticExecutionEnabled: observation.checkin?.enabled,
  ...(Object.hasOwn(observation.checkin || {}, "customUrl")
    ? { checkinUrl: observation.checkin.customUrl }
    : {}),
});
// Increment when selection semantics change so existing deliveries are reconsidered.
const imageAliasRulesVersion = 1;
const imageFamilies = {
  gpt: /^gpt-image(?:[-.]|$)/i,
  gemini: /^gemini-.*(?:^|[-.])image(?:[-.]|$)/i,
  grok: /^grok-imagine-image(?:[-.]|$)/i,
};
const imageAliases = (models) => Object.fromEntries(
  Object.entries(imageFamilies).flatMap(([alias, pattern]) => {
    if (models.includes(alias)) return [];
    const candidates = models.filter((model) => pattern.test(model));
    candidates.sort((a, b) => {
      const version = (name) => (name.match(/\d+/g) || []).map(Number);
      const av = version(a), bv = version(b);
      for (let i = 0; i < Math.max(av.length, bv.length); i++) {
        const difference = (bv[i] || 0) - (av[i] || 0);
        if (difference) return difference;
      }
      // Prefer the unqualified model over variants for the same version.
      return a.length - b.length || a.localeCompare(b, "en");
    });
    return candidates.length ? [[alias, candidates[0]]] : [];
  }),
);

const owned = (r) => ({
  name: r.name,
  base_url: r.base_url || "",
  models: (r.models || "").split(",").filter(Boolean).sort().join(","),
  status: r.status,
  type: r.type,
  header_override: r.header_override || "",
  setting: r.setting || "",
  model_mapping: r.model_mapping || "",
  priority: r.priority || 0,
  weight: r.weight ?? 100,
});
const active = (c) =>
  c.enabled &&
  !archiveOf(c).length &&
  !isRemoved(c) &&
  !["paused", "maintenance", "closed"].includes(c.management?.state) &&
  !c.management?.prohibited;
const bootstrapChannel = (c) =>
  c.onboarding?.target === "newapi" &&
  !(c.models || []).length &&
  !gatewayBlock(c) &&
  !archiveOf(c).length &&
  !isRemoved(c) &&
  !["paused", "closed", "maintenance"].includes(c.management?.state) &&
  !c.management?.prohibited;

// One durable outbox serves all targets. Credentials stay in the vault; jobs contain references only.
export class Distribution {
  constructor(store, resources, sources, gateway, fetcher = fetch) {
    Object.assign(this, { store, resources, sources, gateway });
    this.notion = new NotionMirror(store, fetcher);
    this.running = false;
  }
  config(id) {
    if (!targetNames[id]) throw new Problem(404, "同步目标不存在");
    return {
      id,
      name: targetNames[id],
      enabled: false,
      version: 1,
      ...(this.store.setting(`target:${id}`) || {}),
    };
  }
  hubEligibility(a) {
    const source = this.config("all-api-hub").sourceId || "all-api-hub";
    if (a.mergedInto) return { state: "not_applicable", reason: "账号已合并" };
    if (
      a.sourceObservation?.source === source &&
      a.sourceObservation.present !== false
    )
      return {
        state: "linked",
        reason: "已关联插件账号，继续同步余额与签到观察",
      };
    if (a.hubIntegration === "none" || a.checkinEnabled === false)
      return { state: "not_applicable", reason: "无需签到且未关联插件账号" };
    return { state: "needs_link", reason: "需要在插件完成登录关联" };
  }
  managedEntries(id) {
    const t = this.config(id);
    return this.entries(id).filter(
      (e) =>
        !t.baselineSubjects?.includes(e.subject) ||
        t.managedSubjects?.includes(e.subject),
    );
  }
  currentJobs(id) {
    if (
      !this.config(id).enabled &&
      !this.store.list("delivery").some((j) => j.target === id)
    )
      return [];
    const cacheKey = `${this.store.revision}:${Math.floor(Date.now() / 5000)}`;
    this.jobCache ||= new Map();
    if (this.jobCache.get(id)?.key === cacheKey)
      return this.jobCache.get(id).jobs;
    const entries = new Map(
      this.managedEntries(id).map((e) => [e.subject, digest(e.payload)]),
    );
    const jobs = [
      ...new Map(
        this.store
          .list("delivery")
          .filter(
            (j) =>
              j.target === id &&
              j.state !== "superseded" &&
              entries.get(j.subject) === j.revision,
          )
          .map((j) => [j.subject, j]),
      ).values(),
    ];
    this.jobCache.set(id, { key: cacheKey, jobs });
    return jobs;
  }
  list() {
    return Object.keys(targetNames).map((id) => {
      const t = this.config(id),
        jobs = this.currentJobs(id);
      const notApplicable =
        id === "all-api-hub"
          ? this.store
              .list("account")
              .filter(
                (a) =>
                  !a.mergedInto && !this.store.get("site", a.siteId)?.removed,
              )
              .filter((a) => this.hubEligibility(a).state === "not_applicable")
              .length
          : 0;
      return {
        ...publicValue(t),
        credentialStatus: t.credentialId ? "present" : "missing",
        counts: {
          ...Object.fromEntries(
            [
              "pending",
              "running",
              "applied",
              "failed",
              "conflict",
              "waiting",
            ].map((s) => [s, jobs.filter((j) => j.state === s).length]),
          ),
          not_applicable: notApplicable,
        },
        lastAppliedAt:
          jobs
            .filter((j) => j.state === "applied")
            .map((j) => j.appliedAt)
            .sort()
            .at(-1) || null,
      };
    });
  }
  save(id, version, changes) {
    const t = this.config(id);
    if (t.version !== version)
      throw new Problem(
        409,
        "同步设置已改变",
        { currentVersion: t.version },
        "version_conflict",
      );
    if (changes.enabled && !t.adoptedAt)
      throw new Problem(409, "请先预览并确认首次接管");
    const changedDestination = [
      "sourceId",
      "databaseId",
      "dataSourceId",
      "rootId",
    ].some((k) => Object.hasOwn(changes, k) && changes[k] !== t[k]);
    const next = {
      ...t,
      ...changes,
      version: version + 1,
      ...(changedDestination ? { enabled: false, adoptedAt: null } : {}),
    };
    this.store.transaction(() => {
      if (changedDestination) {
        for (const link of this.store
          .list("targetLink")
          .filter((l) => l.target === id)) {
          this.store.put("targetLinkHistory", {
            ...link,
            id: randomUUID(),
            previousId: link.id,
          });
          this.store.db
            .prepare("DELETE FROM entities WHERE kind='targetLink' AND id=?")
            .run(link.id);
        }
        for (const j of this.store
          .list("delivery")
          .filter((j) => j.target === id && j.state !== "applied"))
          this.store.put("delivery", { ...j, state: "superseded" });
      }
      this.store.setting(`target:${id}`, next);
    });
    return this.list().find((x) => x.id === id);
  }
  credential(id, version, value) {
    const t = this.config(id);
    if (t.version !== version)
      throw new Problem(
        409,
        "同步设置已改变",
        { currentVersion: t.version },
        "version_conflict",
      );
    this.store.setting(`target:${id}`, {
      ...t,
      credentialId: this.store.secret(value, t.credentialId),
      version: version + 1,
    });
    return this.list().find((x) => x.id === id);
  }
  source(t) {
    return t.sourceId ? this.sources.get(t.sourceId) : this.gateway.target();
  }
  routing(c) {
    const rights = entitlement(this.store.get("account", c.accountId)),
      p = policies(this.store);
    const result = {
      available: rights.available,
      reasons: rights.reasons,
      priority: null,
      weight: null,
    };
    if (
      p.autoApply &&
      autoManaged(this.store, c) &&
      routableModels(this.store, c).length
    ) {
      const offerings = routableModels(this.store, c).map((model) =>
        this.store
          .list("offering")
          .find((o) => o.channelId === c.id && o.modelId === model),
      );
      if (offerings.every(Boolean)) {
        const grades = offerings.map((o) => {
          const g = o.grade || this.gateway.grade(o);
          return {
            ...g,
            priority:
              g.tier === "backup"
                ? 0
                : rights.daily
                  ? g.tier === "preferred"
                    ? 400
                    : 300
                  : g.tier === "preferred"
                    ? 200
                    : 100,
          };
        });
        if (grades.every((g) => g.samples >= p.samples)) {
          result.priority = Math.min(...grades.map((g) => g.priority));
          result.weight =
            usageOf(c) === "general"
              ? Math.round(
                  grades.reduce((sum, g) => sum + g.weight, 0) / grades.length,
                )
              : 100;
        }
      }
    }
    return result;
  }
  entries(id) {
    if (id === "chrome-bookmarks")
      return [
        { subject: "bookmarks", payload: bookmarkPlan(this.resources) },
      ].map((e) => {
        delete e.payload.generatedAt;
        return e;
      });
    const sites = this.store
      .list("site")
      .filter((s) => !s.removed && !s.mergedInto);
    const channels = this.store
      .list("channel")
      .filter((c) => !c.sourceOnly && !c.mergedInto && !isInternal(c));
    if (id === "notion")
      return sites.map((s) => ({
        subject: s.id,
        payload: this.notion.project(this.resources.detail(s.id)),
      }));
    if (id === "all-api-hub")
      return this.store
        .list("account")
        .filter(
          (a) =>
            !a.mergedInto &&
            sites.some((s) => s.id === a.siteId) &&
            this.hubEligibility(a).state !== "not_applicable",
        )
        .map((a) => {
          const s = sites.find((s) => s.id === a.siteId);
          return {
            subject: a.id,
            payload: {
              centerAccountId: a.id,
              externalId:
                a.sourceObservation?.source ===
                (this.config(id).sourceId || "all-api-hub")
                  ? a.sourceObservation.externalId
                  : null,
              siteId: s.id,
              name: s.name,
              url: s.url,
              checkinUrl: s.checkinUrl || null,
              automaticExecutionEnabled: a.checkinAccountId || a.checkinArchive?.active
                ? false
                : a.checkinEnabled ?? null,
              disabled: a.enabled == null ? null : !a.enabled,
            },
          };
        });
    return channels
      .filter((c) =>
        id === "sillytavern"
          ? usageOf(c) === "rp" ||
            !!this.store.get("targetLink", `${id}:${c.id}`)
          : usageOf(c) !== "rp" ||
            !!c.gateway ||
            !!this.store.get("targetLink", `${id}:${c.id}`),
      )
      .filter(
        (c) =>
          id !== "newapi" ||
          active(c) ||
          bootstrapChannel(c) ||
          !!this.store.get("targetLink", `${id}:${c.id}`)?.remoteId ||
          c.gateway?.sourceId === this.source(this.config(id)).id,
      )
      .map((c) => ({
        subject: c.id,
        payload: {
          channelId: c.id,
          siteId: c.siteId,
          accountId: c.accountId,
          name: c.name,
          baseUrl:
            id === "newapi" ? canonicalApi(c.baseUrl, c.protocol) : c.baseUrl,
          protocol: c.protocol,
          models:
            id === "newapi" ? routableModels(this.store, c) : c.models || [],
          ...(id === "newapi" && Object.keys(imageAliases(routableModels(this.store, c))).length ? {
            imageAliases: imageAliases(routableModels(this.store, c)),
            imageAliasRulesVersion,
          } : {}),
          usage: usageOf(c),
          tags: tagsOf(c),
          enabled:
            active(c) &&
            (id === "newapi"
              ? usageOf(c) !== "rp" && c.gatewayAllowed !== false
                && routableModels(this.store, c).length > 0
              : usageOf(c) === "rp"),
          order: c.order || 0,
          credentialId: c.credentialId || null,
          credentialHeadersId: c.credentialHeadersId || null,
          nativeCredentialRef: c.nativeCredentialRef || null,
          credentialFingerprint: c.credentialId
            ? this.store.db
                .prepare("SELECT fingerprint FROM credentials WHERE id=?")
                .get(c.credentialId)?.fingerprint
            : null,
          routing: id === "newapi" ? this.routing(c) : null,
          connectionVersion: c.connectionVersion || 1,
          headerValues: channelHeaders(this.store, c),
        },
      }));
  }
  revision(id) {
    return digest({
      destination:
        id === "newapi"
          ? (({ id, url, userId, version, credentialId }) => ({
              id,
              url,
              userId,
              version,
              credentialId,
            }))(this.source(this.config(id)))
          : null,
      config: this.config(id).version,
      entries: this.entries(id),
    });
  }
  async preview(id) {
    const t = this.config(id),
      entries = this.entries(id),
      rows = [];
    let remotes = [],
      notionPages = [];
    if (id === "newapi")
      remotes = await this.sources.pages(this.source(t), "/api/channel/");
    if (id === "notion") {
      const destination = await this.notion.inspect(t);
      Object.assign(t, destination);
      notionPages = await this.notion.pages(t);
    }
    for (const e of entries) {
      const link = this.store.get("targetLink", `${id}:${e.subject}`);
      const c = id === "newapi" ? this.store.get("channel", e.subject) : null;
      const remote =
        id === "newapi"
          ? remotes.find(
              (r) =>
                String(r.id) ===
                  String(
                    link?.remoteId ||
                      (c?.gateway?.sourceId === this.source(t).id
                        ? c.gateway.channelId
                        : ""),
                  ) || r.tag === `arc-managed-${e.subject}`,
            )
          : null;
      const account =
        id === "all-api-hub" ? this.store.get("account", e.subject) : null;
      const observed = account?.sourceObservation;
      const initial = observed ? hubConfiguration(observed) : null;
      const notionPage =
        id === "notion" && !link?.remoteId
          ? this.notion.match(notionPages, e.payload)
          : null;
      const baseline = remote ? owned(remote) : link?.snapshot || initial;
      const conflict = !!(
        remote &&
        link?.snapshot &&
        digest(baseline) !== digest(link.snapshot)
      );
      rows.push({
        subject: e.subject,
        name: e.payload.name || e.payload.title || "公益站书签",
        action:
          id === "all-api-hub" && !e.payload.externalId
            ? "waiting_login"
            : conflict
              ? "conflict"
              : e.payload.enabled === false || e.payload.disabled
                ? id === "newapi" && (!remote || remote.status === 2)
                  ? "keep"
                  : "disable"
                : link ||
                    remote ||
                    notionPage ||
                    (id === "all-api-hub" && e.payload.externalId)
                  ? "update"
                  : "create",
        current: publicValue(baseline),
        desired: publicValue({ ...e.payload, headerValues: undefined }),
        remoteId: remote?.id || link?.remoteId || notionPage?.id || null,
        baseline,
      });
    }
    const preview = this.store.put("distributionPreview", {
      id: randomUUID(),
      target: id,
      revision: this.revision(id),
      configVersion: t.version,
      destination: { dataSourceId: t.dataSourceId, databaseId: t.databaseId },
      rows,
      createdAt: now(),
    });
    return publicValue({
      previewId: preview.id,
      target: id,
      rows,
      browserReadbackRequired: [
        "all-api-hub",
        "sillytavern",
        "chrome-bookmarks",
      ].includes(id),
    });
  }
  confirm(id, previewId, subjectIds) {
    const p = this.store.require("distributionPreview", previewId),
      t = this.config(id);
    if (p.target !== id) throw new Problem(400, "预览目标不一致");
    if (p.confirmedAt) {
      if (
        subjectIds &&
        !same(
          [...subjectIds].sort(),
          [...(p.selectedSubjects || p.rows.map((r) => r.subject))].sort(),
        )
      )
        throw new Problem(409, "已确认的预览不能扩大接管范围");
      return this.list().find((x) => x.id === id);
    }
    if (p.configVersion !== t.version || p.revision !== this.revision(id))
      throw new Problem(409, "预览后资料已变化，请重新预览");
    const selected = subjectIds || p.rows.map((r) => r.subject);
    if (
      !selected.length ||
      selected.some((subject) => !p.rows.some((r) => r.subject === subject))
    )
      throw new Problem(400, "请选择预览中的接管范围");
    return this.store.transaction(() => {
      for (const row of p.rows.filter((r) => selected.includes(r.subject))) {
        this.store.put("targetLink", {
          ...(this.store.get("targetLink", `${id}:${row.subject}`) || {}),
          id: `${id}:${row.subject}`,
          target: id,
          subject: row.subject,
          remoteId: row.remoteId,
          snapshot: row.baseline,
          approvedModels: row.desired.models || [],
          approvedConnectionVersion: row.desired.connectionVersion,
          state: row.action === "conflict" ? "conflict" : "adopted",
        });
      }
      this.store.setting(`target:${id}`, {
        ...t,
        ...Object.fromEntries(
          Object.entries(p.destination).filter(([, v]) => v),
        ),
        enabled: true,
        adoptedAt: t.adoptedAt || now(),
        managedSubjects: [
          ...new Set([...(t.managedSubjects || []), ...selected]),
        ],
        baselineSubjects: [
          ...new Set([
            ...(t.baselineSubjects || []),
            ...p.rows.map((r) => r.subject),
          ]),
        ],
        version: t.version + 1,
      });
      this.store.put("distributionPreview", {
        ...p,
        selectedSubjects: selected,
        confirmedAt: now(),
      });
      this.reconcile(id);
      return this.list().find((x) => x.id === id);
    });
  }
  reconcile(only) {
    for (const id of Object.keys(targetNames).filter(
      (id) => !only || only === id,
    )) {
      const target = this.config(id);
      if (!target.enabled) continue;
      if (id === "all-api-hub") this.observeHub(target);
      const entries = this.managedEntries(id);
      const subjects = new Set(entries.map((e) => e.subject));
      for (const j of this.store
        .list("delivery")
        .filter(
          (j) =>
            j.target === id &&
            j.state !== "superseded" &&
            !subjects.has(j.subject),
        ))
        this.store.put("delivery", {
          ...j,
          state: "superseded",
          supersededAt: now(),
          reason: "配置已合并、移除或不再需要分发；保留历史",
        });
      for (const e of entries) {
        if (
          target.baselineSubjects?.includes(e.subject) &&
          !target.managedSubjects?.includes(e.subject)
        )
          continue;
        const revision = digest(e.payload),
          link = this.store.get("targetLink", `${id}:${e.subject}`);
        const jobs = this.store
          .list("delivery")
          .filter((j) => j.target === id && j.subject === e.subject);
        const latest = jobs.filter((j) => j.state !== "superseded").at(-1);
        for (const j of jobs.filter(
          (j) => j.state === "conflict" && j.id !== latest?.id,
        ))
          this.store.put("delivery", {
            ...j,
            state: "superseded",
            supersededBy: latest.id,
          });
        if (latest?.revision === revision) continue;
        for (const j of jobs.filter(
          (j) =>
            ["pending", "waiting", "failed", "conflict"].includes(j.state) ||
            (j.state === "running" &&
              Date.parse(j.leaseUntil || 0) <= Date.now()),
        ))
          this.store.put("delivery", { ...j, state: "superseded" });
        this.store.put("delivery", {
          id: randomUUID(),
          target: id,
          subject: e.subject,
          revision,
          payload: e.payload,
          state: link?.state === "conflict" ? "conflict" : "pending",
          createdAt: now(),
          attempts: 0,
        });
      }
    }
  }
  diff(id) {
    const j = this.store.require("delivery", id),
      link = this.store.get("targetLink", `${j.target}:${j.subject}`),
      p = j.payload;
    const desired =
      j.target === "newapi"
        ? {
            name: p.name,
            base_url: p.baseUrl,
            models: p.models.join(","),
            status: p.enabled ? 1 : 2,
          }
        : j.target === "all-api-hub"
          ? {
              name: p.name,
              checkinUrl: p.checkinUrl,
              automaticExecutionEnabled: p.automaticExecutionEnabled,
              disabled: p.disabled,
            }
          : Object.fromEntries(
              ["name", "baseUrl", "protocol", "models", "enabled", "order"].map(
                (k) => [k, p[k]],
              ),
            );
    const actual = publicValue(link?.conflictSnapshot || link?.snapshot || {});
    return {
      id,
      changes: Object.keys(desired)
        .filter(
          (k) =>
            (j.target !== "all-api-hub" || hubOwnsField(p, k)) &&
            !same(desired[k], actual[k]),
        )
        .map((field) => ({
          field,
          center: desired[field] ?? null,
          target: actual[field] ?? null,
        })),
    };
  }
  jobs(query = {}) {
    const jobs = Object.keys(targetNames)
      .filter((id) => !query.target || id === query.target)
      .flatMap((id) => this.currentJobs(id));
    const result = jobs
      .filter((j) => !query.subject || query.subject === j.subject)
      .sort((a, b) => b.createdAt.localeCompare(a.createdAt))
      .map((j) =>
        publicValue({ ...j, payload: undefined, receipt: undefined }),
      );
    if (!query.target || query.target === "all-api-hub") {
      for (const a of this.store
        .list("account")
        .filter(
          (a) =>
            !a.mergedInto &&
            (!query.subject || query.subject === a.id) &&
            !this.store.get("site", a.siteId)?.removed,
        )) {
        const status = this.hubEligibility(a);
        if (status.state === "not_applicable")
          result.push({
            id: `not-applicable:${a.id}`,
            subject: a.id,
            target: "all-api-hub",
            ...status,
          });
      }
    }
    return result.slice(0, query.subject ? undefined : 200);
  }
  channelStatus(id) {
    return ["newapi", "sillytavern"].flatMap((target) =>
      this.currentJobs(target)
        .filter((j) => j.subject === id)
        .map((j) =>
          publicValue({ ...j, payload: undefined, receipt: undefined }),
        ),
    );
  }
  observeNewApi(sourceId, channels, startedAt) {
    const target = this.config("newapi");
    if (!target.enabled || this.source(target).id !== sourceId) return;
    for (const link of this.store
      .list("targetLink")
      .filter((l) => l.target === "newapi" && l.remoteId)) {
      // An inventory read begun before a write cannot contradict its readback.
      if (Date.parse(link.appliedAt || 0) > startedAt) continue;
      const remote = channels.find(
        (c) => String(c.id) === String(link.remoteId),
      );
      if (!remote) continue;
      this.observeConfiguration(link, owned(remote), now());
    }
  }
  observeHub(target) {
    for (const link of this.store
      .list("targetLink")
      .filter((l) => l.target === "all-api-hub")) {
      const a = this.store.get("account", link.subject),
        observed = a?.sourceObservation;
      if (
        !observed?.siteName ||
        observed.source !== (target.sourceId || "all-api-hub") ||
        observed.externalId !== link.remoteId ||
        Date.parse(observed.observedAt) <= Date.parse(link.appliedAt || 0)
      )
        continue;
      this.observeConfiguration(
        link,
        hubConfiguration(observed, link.snapshot),
        observed.observedAt,
      );
    }
  }
  observeConfiguration(link, actual, observedAt) {
    if (Date.parse(observedAt) <= Date.parse(link.observedAt || 0)) return;
    const job = this.store
      .list("delivery")
      .filter(
        (j) =>
          j.target === link.target &&
          j.subject === link.subject &&
          j.state !== "superseded",
      )
      .at(-1);
    const changed =
      link.snapshot &&
      (link.target === "all-api-hub"
        ? Object.keys(actual).some(
            (field) =>
              hubOwnsField(job?.payload, field) &&
              !same(
                actual[field],
                hubReported(link.snapshot, job?.payload, field),
              ),
          )
        : digest(actual) !== digest(link.snapshot));
    const conflict = changed && job?.state === "applied";
    this.store.put("targetLink", {
      ...link,
      observedSnapshot: actual,
      observedAt,
      ...(conflict || link.state === "conflict"
        ? { state: "conflict", conflictSnapshot: actual }
        : {}),
    });
    if (conflict)
      this.store.put("delivery", {
        ...job,
        state: "conflict",
        reason: `${targetNames[link.target]} 配置已改变，请处理同步差异`,
      });
  }
  runtimeEnabled(c) {
    if (usageOf(c) === "rp") return null;
    const link = this.store.get("targetLink", `newapi:${c.id}`);
    if (
      link?.observedSnapshot &&
      Date.parse(link.observedAt) >= Date.parse(link.appliedAt || 0)
    )
      return link.observedSnapshot.status === 1;
    if (link?.snapshot && link.appliedAt) return link.snapshot.status === 1;
    if (link?.snapshot && link.configuredAt) return link.snapshot.status === 1;
    const observation = c.sourceObservation;
    if (
      observation?.gateway?.sourceId === c.gateway?.sourceId &&
      String(observation?.gateway?.channelId) ===
        String(c.gateway?.channelId) &&
      (this.store.setting("sources") || []).some(
        (s) => s.id === c.gateway?.sourceId && s.kind === "newapi",
      )
    )
      return observation.present !== false && observation.enabled === true;
    return null;
  }
  retry(id) {
    const j = this.store.require("delivery", id);
    if (j.state === "applied" || j.state === "superseded")
      throw new Problem(409, "该任务不需要重试");
    if (j.state === "conflict")
      throw new Problem(409, "请先选择采用目标或恢复中心配置");
    return this.store.put("delivery", {
      ...j,
      state: "pending",
      retryAt: null,
      reason: null,
      leaseUntil: null,
    });
  }
  async resolve(id, choice) {
    const j = this.store.require("delivery", id),
      linkId = `${j.target}:${j.subject}`,
      link = this.store.require("targetLink", linkId);
    const current = this.entries(j.target).find((e) => e.subject === j.subject);
    if (current && digest(current.payload) !== j.revision)
      throw new Problem(409, "中心配置已变化，请读取最新同步任务");
    if (j.state !== "conflict") throw new Problem(409, "此任务没有待处理冲突");
    if (choice === "target") {
      const remote =
        j.target === "newapi"
          ? owned(
              await this.sources.request(
                this.source(this.config(j.target)),
                `/api/channel/${link.remoteId}`,
              ),
            )
          : link.conflictSnapshot;
      if (!remote) throw new Problem(409, "请让目标重新回报当前配置");
      this.store.transaction(() => {
        // Center updates reconcile against this link, so it must read as adopted first.
        this.store.put("targetLink", {
          ...link,
          snapshot: remote,
          state: "adopted",
          conflictSnapshot: null,
        });
        if (j.target === "newapi") {
          const c = this.store.require("channel", j.subject);
          this.resources.update("channel", c.id, c.version, {
            name: remote.name,
            baseUrl: remote.base_url,
            models: remote.models.split(",").filter(Boolean),
            enabled: remote.status === 1,
          });
        } else if (j.target === "all-api-hub") {
          const a = this.store.require("account", j.subject),
            s = this.store.require("site", a.siteId);
          this.resources.update("site", s.id, s.version, {
            name: remote.name,
            checkinUrl: remote.checkinUrl || null,
          });
          if (
            remote.automaticExecutionEnabled != null ||
            remote.disabled != null
          )
            this.resources.update("account", a.id, a.version, {
              ...(remote.automaticExecutionEnabled != null
                ? { checkinEnabled: remote.automaticExecutionEnabled }
                : {}),
              ...(remote.disabled != null ? { enabled: !remote.disabled } : {}),
            });
        } else if (j.target === "sillytavern") {
          const c = this.store.require("channel", j.subject);
          const { name, baseUrl, protocol, models, order, enabled } = remote;
          this.resources.update("channel", c.id, c.version, {
            name,
            baseUrl,
            protocol,
            models,
            order,
            enabled,
          });
        } else throw new Problem(400, "镜像不支持反向采用配置");
        this.store.put("targetLink", {
          ...link,
          snapshot: remote,
          state: "applied",
          conflictSnapshot: null,
        });
        this.store.put("delivery", { ...j, state: "superseded" });
        this.reconcile(j.target);
      });
    } else {
      this.store.put("targetLink", {
        ...link,
        snapshot: link.conflictSnapshot || link.snapshot,
        state: "adopted",
        conflictSnapshot: null,
      });
      this.store.put("delivery", {
        ...j,
        state: "pending",
        force: true,
        retryAt: null,
      });
    }
    return { resolved: true };
  }
  async tick() {
    if (this.running) return;
    if (this.lastTick && Date.now() - this.lastTick < 5000) return;
    this.lastTick = Date.now();
    this.running = true;
    try {
      this.reconcile();
      const j = this.store
        .list("delivery")
        .find(
          (j) =>
            ["pending", "failed", "waiting", "running"].includes(j.state) &&
            ["newapi", "notion"].includes(j.target) &&
            this.config(j.target).enabled &&
            (!j.retryAt || Date.parse(j.retryAt) <= Date.now()) &&
            (!j.leaseUntil || Date.parse(j.leaseUntil) <= Date.now()),
        );
      if (!j) return;
      this.store.put("delivery", {
        ...j,
        state: "running",
        leaseUntil: new Date(Date.now() + 120000).toISOString(),
        attempts: j.attempts + 1,
      });
      try {
        const result =
          j.target === "newapi"
            ? await this.applyNewApi(j)
            : await this.notion.apply(this.config("notion"), j);
        this.finish(j.id, result);
      } catch (e) {
        const state =
          e.code === "target_conflict"
            ? "conflict"
            : e.statusCode === 409
              ? "waiting"
              : "failed";
        this.store.put("delivery", {
          ...this.store.require("delivery", j.id),
          state,
          reason: errorMessage(e),
          retryAt: new Date(
            Date.now() +
              Math.min(3600, 60 * 2 ** Math.min(j.attempts, 6)) * 1000,
          ).toISOString(),
          leaseUntil: null,
        });
      }
    } finally {
      this.running = false;
    }
  }
  finish(id, result) {
    const j = this.store.require("delivery", id),
      linkId = `${j.target}:${j.subject}`,
      link = this.store.get("targetLink", linkId) || {
        id: linkId,
        target: j.target,
        subject: j.subject,
      };
    const state = result.state || "applied";
    if (j.target === "newapi" && state === "applied") {
      for (const o of this.store
        .list("offering")
        .filter(
          (o) =>
            o.channelId === j.subject && j.payload.models?.includes(o.modelId),
        ))
        if (["pending_sync", "distributed"].includes(o.apply?.state))
          this.store.put("offering", {
            ...o,
            apply: {
              state: "distributed",
              at: now(),
              remoteId: result.remoteId,
            },
          });
    }
    this.store.put("delivery", {
      ...j,
      state,
      reason: result.reason || null,
      appliedAt: state === "applied" ? now() : null,
      leaseUntil: null,
      receipt: result,
      retryAt:
        state === "waiting"
          ? new Date(Date.now() + 3600000).toISOString()
          : null,
    });
    this.store.put("targetLink", {
      ...link,
      state,
      remoteId: result.remoteId || link.remoteId,
      ...(state === "applied"
        ? {
            snapshot: result.snapshot,
            appliedRevision: j.revision,
            appliedAt: now(),
          }
        : state === "waiting" && result.remoteId && result.snapshot
          ? { snapshot: result.snapshot, configuredAt: now() }
          : state === "conflict"
            ? { conflictSnapshot: result.snapshot }
            : {}),
    });
    if (state === "applied") this.onApplied?.(j);
    return { acknowledged: true, id, state };
  }
  async applyNewApi(j) {
    this.gateway.writable();
    if (
      this.entries("newapi").find((e) => e.subject === j.subject) &&
      digest(
        this.entries("newapi").find((e) => e.subject === j.subject).payload,
      ) !== j.revision
    )
      return { state: "superseded", reason: "中心配置已更新" };
    const t = this.config("newapi"),
      source = this.source(t),
      p = j.payload,
      c = this.store.require("channel", j.subject),
      link = this.store.get("targetLink", `newapi:${c.id}`);
    const bootstrap = bootstrapChannel(c);
    const shouldEnable =
      p.enabled && p.routing?.available !== false && !bootstrap;
    if (
      tagsOf(c).includes("client_restricted") &&
      !c.nativePassthrough &&
      shouldEnable
    )
      throw new Problem(409, "等待指定客户端验证 New API 透传");
    if (shouldEnable && (!p.credentialId || !p.models.length))
      throw new Problem(409, "等待补 key 或选定模型");
    if (bootstrap && !p.credentialId) throw new Problem(409, "等待补 key");
    const unverified = p.models.filter(
      (m) =>
        !(
          link?.approvedConnectionVersion === p.connectionVersion &&
          link.approvedModels?.includes(m)
        ) &&
        !this.store
          .list("offering")
          .some(
            (o) => o.channelId === c.id && o.modelId === m && verified(o, c),
          ),
    );
    if (shouldEnable && unverified.length)
      throw new Problem(409, `等待模型任务验证：${unverified.join("、")}`);
    let remote = link?.remoteId
      ? await this.sources.request(source, `/api/channel/${link.remoteId}`)
      : await findByTag(this.sources, source, `arc-managed-${c.id}`);
    if (!remote && !shouldEnable && !bootstrap) {
      if (p.enabled)
        throw new Problem(409, p.routing?.reasons.join("、") || "权益尚不可用");
      return { remoteId: null, snapshot: null };
    }
    let mapping = {};
    if (remote?.model_mapping) {
      try {
        mapping = JSON.parse(remote.model_mapping);
        if (!mapping || Array.isArray(mapping) || typeof mapping !== "object") throw new Error();
      } catch {
        throw new Problem(409, "New API 模型映射格式无效，无法同步生图别名");
      }
    }
    const previousModels = (link?.snapshot?.models || "").split(",");
    for (const alias of Object.keys(imageFamilies))
      if (previousModels.includes(alias) && !p.models.includes(alias)) delete mapping[alias];
    Object.assign(mapping, p.imageAliases || {});
    const desired = {
      name: p.name,
      base_url: p.baseUrl,
      models: [...new Set([...p.models, ...Object.keys(p.imageAliases || {})])].join(","),
      model_mapping: Object.keys(mapping).length ? JSON.stringify(mapping) : "",
      status: shouldEnable ? 1 : 2,
      ...(p.routing?.priority != null
        ? { priority: p.routing.priority, weight: p.routing.weight }
        : {}),
      auto_ban: 0,
      header_override:
        c.headersManagedBy === "manual" ||
        c.credentialHeadersId ||
        p.headerValues.length
          ? headerOverride(p.headerValues)
          : remote?.header_override || "",
      type: channelType(p.protocol, remote),
    };
    const write = shouldEnable || bootstrap ? desired : {
      status: 2,
      ...(Object.keys(p.imageAliases || {}).length || previousModels.some((m) => Object.hasOwn(imageFamilies, m))
        ? { models: desired.models, model_mapping: desired.model_mapping }
        : {}),
    };
    if (
      remote &&
      link?.snapshot &&
      !j.force &&
      digest(owned(remote)) !== digest(link.snapshot) &&
      digest(owned(remote)) !== digest(j.expectedSnapshot)
    ) {
      this.store.put("targetLink", {
        ...link,
        remoteId: remote.id,
        conflictSnapshot: owned(remote),
        state: "conflict",
      });
      throw new Problem(
        409,
        "New API 托管字段已被外部修改",
        undefined,
        "target_conflict",
      );
    }
    this.store.put("delivery", {
      ...this.store.require("delivery", j.id),
      expectedSnapshot: owned({ ...remote, ...write }),
    });
    if (remote) {
      if (
        Object.entries(write).some(
          ([key, value]) =>
            key !== "auto_ban" && String(remote[key] ?? "") !== String(value),
        )
      )
        await this.sources.configureChannel(source, {
          id: remote.id,
          ...write,
        });
      if (remote.status !== desired.status)
        await this.sources.request(
          source,
          `/api/channel/${remote.id}/status`,
          "POST",
          { status: desired.status },
        );
    } else {
      if (j.creationPending)
        throw new Problem(
          409,
          "上次创建尚未确认，按稳定标识继续回读，避免重复渠道",
        );
      this.store.put("delivery", {
        ...this.store.require("delivery", j.id),
        creationPending: true,
      });
      await this.sources.request(source, "/api/channel/", "POST", {
        mode: "single",
        channel: {
          priority: 0,
          weight: 100,
          ...desired,
          key: this.store.reveal(p.credentialId),
          group: "default",
          tag: `arc-managed-${c.id}`,
          ...passthroughSetting(c),
        },
      });
      remote = await findByTag(this.sources, source, `arc-managed-${c.id}`);
      if (!remote) throw new Problem(502, "创建后尚未回读到渠道");
    }
    if (
      p.enabled &&
      link?.credentialFingerprint !== p.credentialFingerprint &&
      p.credentialId
    )
      await this.sources.configureChannel(source, {
        id: remote.id,
        key: this.store.reveal(p.credentialId),
      });
    const after = await this.sources.request(
      source,
      `/api/channel/${remote.id}`,
    );
    if (
      Object.entries(write).some(
        ([k, v]) =>
          k !== "auto_ban" &&
          String(k === "models" ? v.split(",").sort().join(",") : v) !==
            String(owned(after)[k]),
      )
    )
      throw new Problem(502, "New API 写入后回读不一致");
    this.store.put("targetLink", {
      ...(link || {}),
      id: `newapi:${c.id}`,
      target: "newapi",
      subject: c.id,
      credentialFingerprint: p.credentialFingerprint,
    });
    this.store.put("channel", {
      ...this.store.require("channel", c.id),
      gateway: { sourceId: source.id, channelId: after.id },
      apply: "synced",
    });
    for (const o of this.store
      .list("offering")
      .filter(
        (o) =>
          o.channelId === c.id &&
          o.apply?.state === "pending_sync" &&
          p.models.includes(o.modelId),
      ))
      this.store.put("offering", {
        ...o,
        productionGateway: { sourceId: source.id, channelId: after.id },
        apply: { state: "distributed", at: now() },
      });
    return {
      remoteId: after.id,
      snapshot: owned(after),
      ...(bootstrap
        ? { state: "waiting", reason: "New API 已建档，等待选定模型" }
        : {
            reason:
              !shouldEnable && p.enabled ? p.routing?.reasons.join("、") : null,
          }),
    };
  }
  claim(auth) {
    if (
      auth.role !== "connector" ||
      !["all-api-hub", "chrome-bookmarks", "sillytavern"].includes(
        auth.scope.target,
      )
    )
      throw new Problem(403, "需要绑定目标的独立执行凭据");
    const target = auth.scope.target,
      t = this.config(target);
    if (
      auth.scope.sourceId !==
      (t.sourceId || (target === "chrome-bookmarks" ? "all-api-hub" : target))
    )
      throw new Problem(403, "执行凭据与目标不匹配");
    if (!t.enabled) return { items: [] };
    this.reconcile(target);
    const jobs = this.store
      .list("delivery")
      .filter(
        (j) =>
          j.target === target &&
          ["pending", "failed", "waiting", "running"].includes(j.state) &&
          (!j.retryAt || Date.parse(j.retryAt) <= Date.now()) &&
          (!j.leaseUntil || Date.parse(j.leaseUntil) <= Date.now()) &&
          (!auth.scope.channelIds?.length ||
            auth.scope.channelIds.includes(j.subject)),
      )
      .slice(0, 20);
    return {
      items: jobs
        .map((j) => {
          const lease = randomUUID();
          this.store.put("delivery", {
            ...j,
            state: "running",
            lease,
            leaseUntil: new Date(Date.now() + 120000).toISOString(),
          });
          const link = this.store.get("targetLink", `${target}:${j.subject}`),
            payload = publicValue({ ...j.payload, headerValues: undefined });
          if (target === "sillytavern") {
            payload.credential = j.payload.credentialId
              ? this.store.reveal(j.payload.credentialId)
              : null;
            payload.headers = j.payload.headerValues;
            payload.switchCurrent = false;
            payload.nativeCredentialReference = j.payload.nativeCredentialRef;
            // A gateway transition must finish disabling first.
            const old = this.store.get("targetLink", `newapi:${j.subject}`);
            if (
              j.payload.enabled &&
              old?.remoteId &&
              this.store
                .list("delivery")
                .some(
                  (d) =>
                    d.target === "newapi" &&
                    d.subject === j.subject &&
                    d.state !== "applied" &&
                    d.state !== "superseded",
                )
            ) {
              this.store.put("delivery", {
                ...this.store.require("delivery", j.id),
                state: "waiting",
                leaseUntil: null,
                retryAt: new Date(Date.now() + 60000).toISOString(),
                reason: "等待停用 New API 入口",
              });
              return null;
            }
          }
          return {
            id: j.id,
            lease,
            subject: j.subject,
            revision: j.revision,
            payload,
            expected: publicValue(link?.snapshot),
            force: !!j.force,
            rootId: t.rootId || null,
          };
        })
        .filter(Boolean),
    };
  }
  acknowledge(auth, input) {
    const j = this.store.require("delivery", input.id),
      t = this.config(j.target);
    if (
      auth.role !== "connector" ||
      auth.scope.target !== j.target ||
      auth.scope.sourceId !==
        (t.sourceId ||
          (j.target === "chrome-bookmarks" ? "all-api-hub" : j.target)) ||
      (auth.scope.channelIds?.length &&
        !auth.scope.channelIds.includes(j.subject))
    )
      throw new Problem(403, "无权回执该任务");
    if (
      ["applied", "waiting", "failed", "conflict"].includes(j.state) &&
      j.lease === input.lease
    )
      return { acknowledged: true, id: j.id, state: j.state };
    if (input.lease !== j.lease || j.state !== "running")
      throw new Problem(409, "任务租约已变化，请重新领取");
    if (input.reason) input.reason = errorMessage(input.reason);
    return this.finish(j.id, {
      ...input,
      snapshot: withoutSecrets(input.snapshot),
    });
  }
}
