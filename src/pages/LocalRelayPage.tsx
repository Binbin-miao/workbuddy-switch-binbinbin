import { useEffect, useState } from "react";
import { toast } from "sonner";
import { AlertTriangle, Check, Copy, Eye, EyeOff, Loader2, Play, RefreshCw, Square } from "lucide-react";

import { Alert, AlertDescription, AlertTitle } from "@/components/ui/alert";
import { Badge } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import { Card, CardContent, CardDescription, CardHeader, CardTitle } from "@/components/ui/card";
import { Input } from "@/components/ui/input";
import { Label } from "@/components/ui/label";
import { Select, SelectContent, SelectItem, SelectTrigger, SelectValue } from "@/components/ui/select";
import { Switch } from "@/components/ui/switch";
import * as api from "@/lib/api";
import type { AccountMeta, ModelRelayConfigPatch, ModelRelayStatus } from "@/lib/types";

interface FormDraft {
  port: string;
  accountId: string;
  concurrency: string;
  defaultModel: string;
  modelMapText: string;
  autoStart: boolean;
  scrub11128: boolean;
  retry11128: boolean;
}

function draftFromStatus(s: ModelRelayStatus): FormDraft {
  return {
    port: String(s.port),
    accountId: s.accountId ?? "",
    concurrency: String(s.concurrency),
    defaultModel: s.defaultModel,
    modelMapText: JSON.stringify(s.modelMap ?? {}, null, 2),
    autoStart: s.autoStart,
    scrub11128: s.scrub11128,
    retry11128: s.retry11128,
  };
}

function errMsg(e: unknown): string {
  return e instanceof Error ? e.message : String(e);
}

export default function LocalRelayPage() {
  const [status, setStatus] = useState<ModelRelayStatus | null>(null);
  const [accounts, setAccounts] = useState<AccountMeta[]>([]);
  const [loading, setLoading] = useState(true);
  const [loadError, setLoadError] = useState<string | null>(null);
  const [busy, setBusy] = useState(false);
  const [showToken, setShowToken] = useState(false);
  const [draft, setDraft] = useState<FormDraft | null>(null);

  useEffect(() => {
    let cancelled = false;
    Promise.all([api.getModelRelayStatus(), api.getAccounts()])
      .then(([s, r]) => {
        if (cancelled) return;
        setStatus(s);
        setDraft(draftFromStatus(s));
        setAccounts(r.accounts);
      })
      .catch((e: unknown) => {
        if (cancelled) return;
        setLoadError(errMsg(e));
      })
      .finally(() => {
        if (!cancelled) setLoading(false);
      });
    return () => {
      cancelled = true;
    };
  }, []);

  async function runAction(fn: () => Promise<ModelRelayStatus>, okMsg?: string) {
    setBusy(true);
    try {
      const s = await fn();
      setStatus(s);
      setDraft(draftFromStatus(s));
      if (okMsg) toast.success(okMsg);
    } catch (e) {
      toast.error(errMsg(e));
      try {
        const s = await api.getModelRelayStatus();
        setStatus(s);
        setDraft(draftFromStatus(s));
      } catch {
        // 保持既有状态展示，避免二次覆盖错误提示。
      }
    } finally {
      setBusy(false);
    }
  }

  async function onSave() {
    if (!draft) return;
    const p = Number(draft.port);
    if (!Number.isInteger(p) || p < 1024 || p > 65535) {
      toast.error("端口需为 1024..=65535 的整数");
      return;
    }
    if (draft.concurrency !== "1" && draft.concurrency !== "2") {
      toast.error("并发数仅支持 1 或 2");
      return;
    }
    let parsedMap: Record<string, string> = {};
    const text = draft.modelMapText.trim();
    if (text) {
      try {
        const parsed: unknown = JSON.parse(text);
        if (!parsed || typeof parsed !== "object" || Array.isArray(parsed)) throw new Error("bad shape");
        for (const v of Object.values(parsed as Record<string, unknown>)) {
          if (typeof v !== "string") throw new Error("bad value");
        }
        parsedMap = parsed as Record<string, string>;
      } catch {
        toast.error("模型映射需为 {外部名: 模型名} 格式的 JSON 对象");
        return;
      }
    }
    const patch: ModelRelayConfigPatch = {
      port: p,
      accountId: draft.accountId,
      concurrency: Number(draft.concurrency),
      defaultModel: draft.defaultModel,
      autoStart: draft.autoStart,
      scrub11128: draft.scrub11128,
      retry11128: draft.retry11128,
      modelMap: parsedMap,
    };
    await runAction(() => api.updateModelRelayConfig(patch), "本地接口配置已保存");
  }

  async function onTestConnection() {
    setBusy(true);
    try {
      const r = await api.testModelRelayConnection();
      toast.success(`本地连通正常（可用模型 ${r.models} 个）`);
    } catch (e) {
      toast.error(errMsg(e));
    } finally {
      setBusy(false);
    }
  }

  async function copyText(text: string, okText: string) {
    try {
      await navigator.clipboard.writeText(text);
      toast.success(okText);
    } catch (e) {
      toast.error(`复制失败：${errMsg(e)}`);
    }
  }

  if (loading) {
    return (
      <div className="flex items-center gap-2 p-6 text-sm text-muted-foreground">
        <Loader2 className="size-4 animate-spin" />
        加载本地接口状态…
      </div>
    );
  }

  if (loadError && !status) {
    return (
      <div className="max-w-4xl space-y-4 p-4 sm:p-6">
        <Alert variant="destructive">
          <AlertTriangle />
          <AlertTitle>本地接口不可用</AlertTitle>
          <AlertDescription>
            <div>{loadError}</div>
            {!api.isDesktop() && !api.isDemoMode() && <div>本地接口仅提供于桌面版 App，webui 模式不支持。</div>}
          </AlertDescription>
        </Alert>
      </div>
    );
  }

  if (!status || !draft) return null;

  const demo = api.isDemoMode();
  const actionDisabled = busy || demo;
  const canStart = Boolean(draft.accountId || status.accountId);
  const base = status.url ?? `http://127.0.0.1:${draft.port}`;

  return (
    <div className="max-w-4xl space-y-4 p-4 sm:p-6">
      <div className="space-y-1">
        <div className="flex items-center gap-2">
          <h1 className="text-lg font-semibold">本地接口</h1>
          <Badge variant="secondary">beta</Badge>
        </div>
        <p className="text-sm text-muted-foreground">
          仅监听 127.0.0.1，为 OpenAI / Anthropic（Claude Code）客户端提供本机接口
        </p>
      </div>

      {demo && (
        <Alert>
          <AlertTitle>截图演示模式</AlertTitle>
          <AlertDescription>当前为截图演示模式，展示虚构数据，操作按钮已禁用。</AlertDescription>
        </Alert>
      )}

      {status.lastError && (
        <Alert variant="destructive">
          <AlertTriangle />
          <AlertTitle>本地接口运行异常</AlertTitle>
          <AlertDescription>{status.lastError}</AlertDescription>
        </Alert>
      )}

      <Card>
        <CardHeader>
          <CardTitle>服务状态与凭据</CardTitle>
          <CardDescription>本地随机 Token 鉴权；更换 Token 后立即生效，无需重启服务。</CardDescription>
        </CardHeader>
        <CardContent className="space-y-5">
          <div className="space-y-2">
            <div className="flex flex-wrap items-center gap-2">
              {status.running ? (
                <>
                  <span className="size-2 rounded-full bg-emerald-500" />
                  <Badge variant="secondary">运行中</Badge>
                </>
              ) : (
                <Badge variant="outline">已停止</Badge>
              )}
              {status.running && status.url && (
                <>
                  <Input readOnly value={status.url} className="min-w-[200px] flex-1" />
                  <Button
                    type="button"
                    variant="outline"
                    onClick={() => void copyText(status.url ?? "", "已复制接口地址")}
                    disabled={busy}
                  >
                    <Copy />复制地址
                  </Button>
                </>
              )}
              {status.running ? (
                <Button
                  type="button"
                  variant="outline"
                  disabled={actionDisabled}
                  onClick={() => void runAction(api.stopModelRelay, "本地接口已停止")}
                >
                  <Square />停止本地接口
                </Button>
              ) : (
                <Button
                  type="button"
                  disabled={actionDisabled || !canStart}
                  onClick={() => void runAction(api.startModelRelay, "本地接口已启动")}
                >
                  {busy ? <Loader2 className="animate-spin" /> : <Play />}启动本地接口
                </Button>
              )}
            </div>
            {status.running ? (
              <p className="text-xs text-muted-foreground">
                当前并发上限 {status.concurrency} · 在途 {status.activeStreams} / 累计请求 {status.totalRequests}
              </p>
            ) : !canStart ? (
              <p className="text-xs text-muted-foreground">请先选择绑定账号并保存配置</p>
            ) : null}
          </div>

          <div className="space-y-2">
            <Label htmlFor="relay-token">本地 Token</Label>
            <div className="flex flex-wrap gap-2">
              <Input
                id="relay-token"
                type={showToken ? "text" : "password"}
                value={status.token}
                readOnly
                className="min-w-[200px] flex-1 font-mono"
              />
              <Button type="button" variant="outline" onClick={() => setShowToken((v) => !v)} disabled={busy}>
                {showToken ? <EyeOff /> : <Eye />}{showToken ? "隐藏" : "显示"}
              </Button>
              <Button
                type="button"
                variant="outline"
                onClick={() => void copyText(status.token, "已复制本地 Token")}
                disabled={busy}
              >
                <Copy />复制 Token
              </Button>
              <Button
                type="button"
                variant="outline"
                disabled={actionDisabled}
                onClick={() => {
                  if (!window.confirm("轮换后旧 Token 立即失效，需要更新各客户端配置。确定轮换？")) return;
                  setShowToken(false);
                  void runAction(api.rotateModelRelayToken, "已轮换本地 Token");
                }}
              >
                <RefreshCw />轮换 Token
              </Button>
            </div>
          </div>
        </CardContent>
      </Card>

      <Card>
        <CardHeader>
          <CardTitle>账号与接口配置</CardTitle>
          <CardDescription>每次请求实时读取所选账号最新凭据，中继本身不会自动刷新凭据。</CardDescription>
        </CardHeader>
        <CardContent className="space-y-5">
          {!status.accountId && !draft.accountId && (
            <Alert>
              <AlertTitle>尚未绑定扣费账号</AlertTitle>
              <AlertDescription>尚未绑定扣费账号：请从下方选择账号后点击「保存配置」，然后再启动本地接口。</AlertDescription>
            </Alert>
          )}

          <div className="space-y-2">
            <Label>扣费账号</Label>
            <Select
              value={draft.accountId || undefined}
              onValueChange={(v) => setDraft({ ...draft, accountId: v })}
            >
              <SelectTrigger>
                <SelectValue placeholder="选择用于扣费的账号" />
              </SelectTrigger>
              <SelectContent>
                {accounts
                  .filter((a) => typeof a.id === "string" && a.id !== "")
                  .map((a) => (
                    <SelectItem key={a.id} value={a.id}>
                      {(a.nickname || a.note || a.uid || a.id)}
                      {a.needsRelogin ? "（需重新登录）" : ""}
                    </SelectItem>
                  ))}
              </SelectContent>
            </Select>
          </div>

          <div className="grid grid-cols-1 gap-4 sm:grid-cols-2">
            <div className="space-y-2">
              <Label htmlFor="relay-default-model">默认映射模型</Label>
              <Input
                id="relay-default-model"
                value={draft.defaultModel}
                placeholder="fast-model"
                onChange={(e) => setDraft({ ...draft, defaultModel: e.target.value })}
              />
              <p className="text-xs text-muted-foreground">
                客户端填 auto、留空或 claude/gpt 等外部模型名且未命中映射时使用（默认 fast-model，不会把 auto 发给上游）
              </p>
            </div>
            <div className="space-y-2">
              <Label htmlFor="relay-port">监听端口</Label>
              <Input
                id="relay-port"
                type="number"
                value={draft.port}
                onChange={(e) => setDraft({ ...draft, port: e.target.value })}
              />
            </div>
          </div>

          <div className="space-y-2">
            <Label>并发数</Label>
            <div className="max-w-xs">
              <Select value={draft.concurrency} onValueChange={(v) => setDraft({ ...draft, concurrency: v })}>
                <SelectTrigger>
                  <SelectValue placeholder="选择并发数" />
                </SelectTrigger>
                <SelectContent>
                  <SelectItem value="1">1（推荐，最稳）</SelectItem>
                  <SelectItem value="2">2（少量加速）</SelectItem>
                </SelectContent>
              </Select>
            </div>
            <p className="text-xs text-muted-foreground">
              默认 1 防高频并发触发风控；满载排队超过 60 秒将返回本地 429 稍后重试
            </p>
          </div>

          <div className="space-y-2">
            <Label htmlFor="relay-model-map">模型映射</Label>
            <textarea
              id="relay-model-map"
              value={draft.modelMapText}
              onChange={(e) => setDraft({ ...draft, modelMapText: e.target.value })}
              rows={5}
              spellCheck={false}
              className="flex w-full rounded-md border border-input bg-transparent px-3 py-2 font-mono text-xs shadow-xs outline-none focus-visible:ring-2 focus-visible:ring-ring/50"
            />
            <p className="text-xs text-muted-foreground">
              外部模型名 → 上游模型名（JSON 对象），例如 {`{"claude-sonnet-4-5":"fast-model"}`}；命中的外部名会优先原样映射（不要填 auto 作为目标值，指向 auto 的映射会被自动丢弃）
            </p>
          </div>

          <div className="space-y-3">
            <div className="flex items-center justify-between gap-4">
              <Label htmlFor="relay-auto-start">App 启动时自动开启本地接口</Label>
              <Switch
                id="relay-auto-start"
                checked={draft.autoStart}
                onCheckedChange={(v) => setDraft({ ...draft, autoStart: v })}
              />
            </div>
            <div className="flex items-center justify-between gap-4">
              <Label htmlFor="relay-scrub">主动清洗系统/助手提示词中的渠道敏感指纹（推荐开启）</Label>
              <Switch
                id="relay-scrub"
                checked={draft.scrub11128}
                onCheckedChange={(v) => setDraft({ ...draft, scrub11128: v })}
              />
            </div>
            <div className="space-y-1">
              <div className="flex items-center justify-between gap-4">
                <Label htmlFor="relay-retry">遇到 11128 渠道拒绝时自动重试两级头梯子（默认关闭；重开会多发最多 2 次请求）</Label>
                <Switch
                  id="relay-retry"
                  checked={draft.retry11128}
                  onCheckedChange={(v) => setDraft({ ...draft, retry11128: v })}
                />
              </div>
              <p className="text-xs text-muted-foreground">风控提醒：开启梯子会提高同一轮对话对上游的重试次数，可能增加触发频率限制的概率。</p>
            </div>
          </div>

          <div className="flex flex-wrap gap-2">
            <Button type="button" disabled={actionDisabled} onClick={() => void onSave()}>
              <Check />保存配置
            </Button>
            <Button type="button" variant="outline" disabled={actionDisabled} onClick={() => void onTestConnection()}>
              {busy ? <Loader2 className="animate-spin" /> : null}测试本地连通
            </Button>
          </div>
        </CardContent>
      </Card>

      <Card>
        <CardHeader>
          <CardTitle>客户端接入指引</CardTitle>
        </CardHeader>
        <CardContent className="space-y-3">
          <div className="space-y-1">
            <p className="text-sm font-medium">OpenAI 兼容 SDK</p>
            <pre className="overflow-x-auto rounded-md bg-muted/60 p-3 text-xs">{`base_url = ${base}/v1\napi_key = <你的本地 Token>\nmodel = auto（自动映射到默认模型 fast-model，或填映射表外部名）`}</pre>
          </div>
          <div className="space-y-1">
            <p className="text-sm font-medium">Claude Code</p>
            <pre className="overflow-x-auto rounded-md bg-muted/60 p-3 text-xs">{`ANTHROPIC_BASE_URL=${base}\nANTHROPIC_AUTH_TOKEN=<你的本地 Token>`}</pre>
          </div>
          <p className="text-xs text-muted-foreground">
            本接口仅绑定本机回环 127.0.0.1；请勿用端口转发/内网穿透把端口暴露到公网或局域网；若怀疑本地 Token 泄露请立即点「轮换 Token」。
          </p>
        </CardContent>
      </Card>
    </div>
  );
}
