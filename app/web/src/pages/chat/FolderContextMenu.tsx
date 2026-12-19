import { useRef, useState, type ReactNode } from 'react';
import { createPortal } from 'react-dom';
import {
  RiEditLine,
  RiChat3Line,
  RiFolder3Line,
  RiFolderAddLine,
  RiDeleteBin6Line,
  RiEyeOffLine,
  RiPushpin2Line,
  RiPushpin2Fill,
  RiArrowRightSLine,
} from 'react-icons/ri';
import { useDismiss } from '../../components/useDismiss';
import type { Folder } from './types';

// Right-click menus for folders and chats, built from scratch via a body
// portal so they escape the sidebar's overflow-auto clip and position at the
// raw cursor point. Both share dismissal (outside click + Escape).

const MENU_WIDTH = 190;
const EDGE_GAP = 8;
const PANEL = 'fixed z-[55] overflow-auto bg-surface rounded-xl shadow-panel py-1';
const ROW_BASE = 'w-full text-left px-3 py-1.5 flex items-center gap-2 text-[13px]';
const ROW = `${ROW_BASE} hover:bg-canvas`;
const ROW_DANGER = `${ROW_BASE} text-err hover:bg-err/10`;

function menuPosition(x: number, y: number) {
  const left = Math.max(EDGE_GAP, Math.min(x, window.innerWidth - MENU_WIDTH - EDGE_GAP));
  const top = Math.max(EDGE_GAP, Math.min(y, window.innerHeight - 160));
  return { left, top, width: MENU_WIDTH, maxHeight: window.innerHeight - top - EDGE_GAP };
}

function MenuRow({
  icon,
  label,
  danger,
  onClick,
  children,
}: {
  icon: ReactNode;
  label: string;
  danger?: boolean;
  onClick?: () => void;
  children?: ReactNode;
}) {
  return (
    <button type="button" onClick={onClick} className={danger ? ROW_DANGER : ROW}>
      <span className="shrink-0 text-sm">{icon}</span>
      <span className="flex-1 truncate">{label}</span>
      {children}
    </button>
  );
}

export interface FolderMenuProps {
  x: number;
  y: number;
  /** True when the folder may host a subfolder (top-level only — keeps depth ≤ 2). */
  canAddSubfolder: boolean;
  onRename: () => void;
  onNewChatHere: () => void;
  onNewSubfolder: () => void;
  onDelete: () => void;
  onClose: () => void;
}

export function FolderContextMenu({
  x,
  y,
  canAddSubfolder,
  onRename,
  onNewChatHere,
  onNewSubfolder,
  onDelete,
  onClose,
}: FolderMenuProps) {
  const ref = useRef<HTMLDivElement | null>(null);
  useDismiss({ open: true, root: ref, onDismiss: onClose });
  const [confirming, setConfirming] = useState(false);

  return createPortal(
    <div ref={ref} style={menuPosition(x, y)} className={PANEL} role="menu">
      <MenuRow
        icon={<RiEditLine />}
        label="Rename"
        onClick={() => {
          onClose();
          onRename();
        }}
      />
      <MenuRow
        icon={<RiChat3Line />}
        label="New chat here"
        onClick={() => {
          onClose();
          onNewChatHere();
        }}
      />
      {canAddSubfolder ? (
        <MenuRow
          icon={<RiFolderAddLine />}
          label="New subfolder"
          onClick={() => {
            onClose();
            onNewSubfolder();
          }}
        />
      ) : null}
      <div className="my-1 border-t border-line" />
      {confirming ? (
        <div className="px-3 py-1.5 flex items-center justify-between gap-2 text-xs">
          <span className="text-err">Delete?</span>
          <span className="flex items-center gap-1.5">
            <button
              type="button"
              onClick={() => {
                onClose();
                onDelete();
              }}
              className="px-2 py-0.5 bg-err text-white border border-line rounded font-medium text-[11px] cursor-pointer"
            >
              Yes
            </button>
            <button
              type="button"
              onClick={() => setConfirming(false)}
              className="px-2 py-0.5 bg-surface border border-line rounded font-medium text-[11px] cursor-pointer"
            >
              No
            </button>
          </span>
        </div>
      ) : (
        <MenuRow icon={<RiDeleteBin6Line />} label="Delete folder" danger onClick={() => setConfirming(true)} />
      )}
    </div>,
    document.body,
  );
}

export interface ChatMenuProps {
  x: number;
  y: number;
  pinned: boolean;
  /** False on a **cron fire** — it groups by its cron job and its `folder_id`
   *  is ignored (`docs/cron-groups.md`), so the whole "Move to folder ▸"
   *  submenu is hidden rather than offering a move that would never show. */
  canMoveToFolder: boolean;
  folders: Folder[];
  onMoveToFolder: (folderId: string | null) => void;
  /** Open the row's inline title editor. Offered on cron fires too: a fire's
   *  own row renders `session.title`, so the rename shows once its group is
   *  expanded. (The collapsed group header is the cron job's title and is
   *  unaffected — renaming a recurring conversation means editing the job.) */
  onRename: () => void;
  onTogglePin: () => void;
  onHide: () => void;
  onClose: () => void;
}

export function ChatContextMenu({
  x,
  y,
  pinned,
  canMoveToFolder,
  folders,
  onMoveToFolder,
  onRename,
  onTogglePin,
  onHide,
  onClose,
}: ChatMenuProps) {
  const ref = useRef<HTMLDivElement | null>(null);
  useDismiss({ open: true, root: ref, onDismiss: onClose });
  const [submenu, setSubmenu] = useState(false);

  const position = menuPosition(x, y);
  const subFlip = position.left + 2 * MENU_WIDTH + EDGE_GAP > window.innerWidth;
  const subLeft = position.left + (subFlip ? -MENU_WIDTH : MENU_WIDTH);

  return createPortal(
    <div ref={ref} style={position} className={PANEL} role="menu">
      {canMoveToFolder ? (
        <>
          <div
            className="relative"
            onMouseEnter={() => setSubmenu(true)}
            onMouseLeave={() => setSubmenu(false)}
          >
            <MenuRow icon={<RiFolder3Line />} label="Move to folder">
              <RiArrowRightSLine className="text-sm text-ink-soft" />
            </MenuRow>
            {submenu ? (
              <div
                style={menuPosition(subLeft, y)}
                className={PANEL}
              >
                <button
                  type="button"
                  onClick={() => {
                    onClose();
                    onMoveToFolder(null);
                  }}
                  className={ROW}
                >
                  <span className="h-3 w-3 shrink-0 rounded-sm border border-line bg-canvas" />
                  <span className="flex-1 truncate text-ink-soft">Uncategorized</span>
                </button>
                {folders.map((f) => (
                  <button
                    key={f.id}
                    type="button"
                    onClick={() => {
                      onClose();
                      onMoveToFolder(f.id);
                    }}
                    className={ROW}
                  >
                    <RiFolder3Line className="shrink-0 text-sm text-ink-soft" aria-hidden />
                    <span className="flex-1 truncate">{f.name}</span>
                  </button>
                ))}
              </div>
            ) : null}
          </div>
          <div className="my-1 border-t border-line" />
        </>
      ) : null}
      <MenuRow
        icon={<RiEditLine />}
        label="Rename"
        onClick={() => {
          onClose();
          onRename();
        }}
      />
      <MenuRow
        icon={pinned ? <RiPushpin2Fill /> : <RiPushpin2Line />}
        label={pinned ? 'Unpin' : 'Pin to top'}
        onClick={() => {
          onClose();
          onTogglePin();
        }}
      />
      <MenuRow
        icon={<RiEyeOffLine />}
        label="Hide"
        onClick={() => {
          onClose();
          onHide();
        }}
      />
    </div>,
    document.body,
  );
}
