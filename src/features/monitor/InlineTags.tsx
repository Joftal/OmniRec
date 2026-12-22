import { useEffect, useRef, useState } from "react";
import type { FocusEvent, KeyboardEvent } from "react";
import { useTranslation } from "react-i18next";
import { TagInput } from "../../components/arc/tag-input/tag-input";
import TagBadge from "../../components/ui/TagBadge";
import type { RoomRecord } from "../../lib/bindings/RoomRecord";
import { useNotify } from "../../lib/notify";
import { parseTags, resolveInlineTagsEscape, MAX_ROOM_TAGS } from "./roomRuleInput";
import { observeRoomRules, patchRoomRules } from "./roomRulesSync";

/** 监控列表里的标签：点击进入 Arc TagInput，Enter/逗号添加，失焦保存。 */
export default function InlineTags({ room }: { room: RoomRecord }) {
  const { t } = useTranslation();
  const notify = useNotify();
  const tagLimit = t("monitor.tagLimit", { max: MAX_ROOM_TAGS });
  const warnTagLimit = () => notify.warning(tagLimit);
  const [editing, setEditing] = useState(false);
  const [tags, setTags] = useState(() => parseTags(room.tags));
  const [saving, setSaving] = useState(false);
  const tagsRef = useRef(tags);
  tagsRef.current = tags;
  const cancellingRef = useRef(false);

  useEffect(() => {
    const next = parseTags(room.tags);
    setTags(next);
    tagsRef.current = next;
  }, [room.tags, room.id]);

  useEffect(() => {
    observeRoomRules(room);
  }, [room]);

  const save = async () => {
    if (saving) return;
    const next = tagsRef.current;
    const text = next.join(", ");
    if (text === room.tags) {
      setEditing(false);
      return;
    }
    setSaving(true);
    try {
      await patchRoomRules(room, { tags: text });
      setEditing(false);
    } catch (err) {
      notify.error(err);
    } finally {
      setSaving(false);
    }
  };

  const onBlur = (event: FocusEvent<HTMLDivElement>) => {
    if (cancellingRef.current) return;
    if (!event.currentTarget.contains(event.relatedTarget as Node | null)) void save();
  };

  // 冒泡阶段处理 Escape：TagInput 已消费（取消了高亮标签）时不取消编辑；
  // 否则放弃本次未保存修改并退出编辑，绝不调用 save()。
  const onKeyDown = (event: KeyboardEvent<HTMLDivElement>) => {
    if (resolveInlineTagsEscape(event.key, event.defaultPrevented) !== "cancel-edit") return;
    event.preventDefault();
    event.stopPropagation();
    cancellingRef.current = true;
    const reset = parseTags(room.tags);
    tagsRef.current = reset;
    setTags(reset);
    setEditing(false);
  };

  if (editing) {
    return (
      <div onBlur={onBlur} onKeyDown={onKeyDown} className="min-w-0">
        <TagInput
          label={t("monitor.colTags")}
          value={tags}
          onValueChange={(next) => {
            if (next.length > MAX_ROOM_TAGS) {
              warnTagLimit();
              return;
            }
            tagsRef.current = next;
            setTags(next);
          }}
          maxTags={MAX_ROOM_TAGS}
          limitMessage={tagLimit}
          onLimit={warnTagLimit}
          placeholder={t("monitor.addTag")}
          formatRemoveLabel={(tag) => t("monitor.tagRemove", { tag })}
          formatSelectedHint={(tag) => t("monitor.tagSelectedHint", { tag })}
          formatDuplicateHint={(tag) => t("monitor.tagDuplicateHint", { tag })}
          formatAddedHint={(tag) => t("monitor.tagAddedHint", { tag })}
          formatRemovedHint={(tag) => t("monitor.tagRemovedHint", { tag })}
          compact
          autoFocus
        />
      </div>
    );
  }

  return (
    <button
      type="button"
      onClick={() => {
        cancellingRef.current = false;
        const next = parseTags(room.tags);
        setTags(next);
        tagsRef.current = next;
        setEditing(true);
      }}
      aria-label={t("monitor.editTags")}
      title={tags.length > 0 ? tags.join(", ") : t("monitor.addTag")}
      className="focus-ring group flex min-h-8 w-full min-w-0 items-center gap-0.5 overflow-hidden rounded-ctl px-0.5 py-1 text-left transition-colors hover:bg-raised"
    >
      {tags.length === 0 ? (
        <span className="min-w-0 truncate text-caption text-faint">{t("monitor.addTag")}</span>
      ) : (
        <span className="flex min-w-0 flex-1 flex-col items-start gap-1">
          {tags.slice(0, MAX_ROOM_TAGS).map((tag) => (
            <TagBadge key={tag} tag={tag} className="max-w-full shrink-0" />
          ))}
          {tags.length > MAX_ROOM_TAGS ? (
            <span className="shrink-0 text-micro text-faint">+{tags.length - MAX_ROOM_TAGS}</span>
          ) : null}
        </span>
      )}
      {tags.length > 0 ? (
        <svg
          width="11"
          height="11"
          viewBox="0 0 16 16"
          fill="none"
          stroke="currentColor"
          strokeWidth="1.4"
          className="ml-auto shrink-0 text-faint opacity-0 transition-opacity group-hover:opacity-100 group-focus-visible:opacity-100"
          aria-hidden
        >
          <path d="M11.2 2.8a1.2 1.2 0 0 1 1.7 1.7l-7.1 7.1-2.4.7.7-2.4 7.1-7.1Z" strokeLinejoin="round" />
        </svg>
      ) : null}
    </button>
  );
}
