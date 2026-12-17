// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

import { editorPathsMatch } from '../../utils/localPath';
import React, { useRef, useState, useEffect, useLayoutEffect } from 'react';
import { useTranslation } from '../../i18n';
import Editor, { OnMount } from '@monaco-editor/react';
import { Save, X, RotateCcw, FileCode } from 'lucide-react';
import { PreviewFile, getFileLanguage } from './types';
import { EDITOR_APPLY_EVENT, EDITOR_READ_EVENT, type EditorApplyDetail, type EditorBufferTarget, type EditorReadDetail } from '../../utils/editorBuffer';

// Monaco AMD loader is pre-configured and warmed up in main.tsx

/** 3x3 grid-dots spinner (same as AeroAgent thinking) */
const GridSpinner: React.FC<{ size?: number; className?: string }> = ({ size = 16, className = '' }) => (
    <svg viewBox="0 0 105 105" xmlns="http://www.w3.org/2000/svg" fill="currentColor" width={size} height={size} className={className}>
        <circle cx="12.5" cy="12.5" r="12.5"><animate attributeName="fill-opacity" begin="0s" dur="1s" values="1;.2;1" calcMode="linear" repeatCount="indefinite"/></circle>
        <circle cx="12.5" cy="52.5" r="12.5"><animate attributeName="fill-opacity" begin="100ms" dur="1s" values="1;.2;1" calcMode="linear" repeatCount="indefinite"/></circle>
        <circle cx="52.5" cy="12.5" r="12.5"><animate attributeName="fill-opacity" begin="300ms" dur="1s" values="1;.2;1" calcMode="linear" repeatCount="indefinite"/></circle>
        <circle cx="52.5" cy="52.5" r="12.5"><animate attributeName="fill-opacity" begin="600ms" dur="1s" values="1;.2;1" calcMode="linear" repeatCount="indefinite"/></circle>
        <circle cx="92.5" cy="12.5" r="12.5"><animate attributeName="fill-opacity" begin="800ms" dur="1s" values="1;.2;1" calcMode="linear" repeatCount="indefinite"/></circle>
        <circle cx="92.5" cy="52.5" r="12.5"><animate attributeName="fill-opacity" begin="400ms" dur="1s" values="1;.2;1" calcMode="linear" repeatCount="indefinite"/></circle>
        <circle cx="12.5" cy="92.5" r="12.5"><animate attributeName="fill-opacity" begin="200ms" dur="1s" values="1;.2;1" calcMode="linear" repeatCount="indefinite"/></circle>
        <circle cx="52.5" cy="92.5" r="12.5"><animate attributeName="fill-opacity" begin="500ms" dur="1s" values="1;.2;1" calcMode="linear" repeatCount="indefinite"/></circle>
        <circle cx="92.5" cy="92.5" r="12.5"><animate attributeName="fill-opacity" begin="700ms" dur="1s" values="1;.2;1" calcMode="linear" repeatCount="indefinite"/></circle>
    </svg>
);

// Tokyo Night theme colors - in honor of Antigravity! 🌃
const tokyoNightTheme = {
    base: 'vs-dark' as const,
    inherit: true,
    rules: [
        { token: 'comment', foreground: '565f89', fontStyle: 'italic' },
        { token: 'keyword', foreground: '9d7cd8' },
        { token: 'string', foreground: '9ece6a' },
        { token: 'number', foreground: 'ff9e64' },
        { token: 'type', foreground: '2ac3de' },
        { token: 'function', foreground: '7aa2f7' },
        { token: 'variable', foreground: 'c0caf5' },
        { token: 'constant', foreground: 'ff9e64' },
        { token: 'tag', foreground: 'f7768e' },
        { token: 'attribute.name', foreground: '73daca' },
        { token: 'attribute.value', foreground: '9ece6a' },
        { token: 'delimiter', foreground: '89ddff' },
        { token: 'operator', foreground: '89ddff' },
    ],
    colors: {
        'editor.background': '#1a1b26',
        'editor.foreground': '#c0caf5',
        'editorLineNumber.foreground': '#3b4261',
        'editorLineNumber.activeForeground': '#737aa2',
        'editor.selectionBackground': '#33467c',
        'editor.lineHighlightBackground': '#1e2030',
        'editorCursor.foreground': '#c0caf5',
        'editorWhitespace.foreground': '#3b4261',
        'editorIndentGuide.background': '#3b4261',
        'editor.selectionHighlightBackground': '#3d59a1',
        'editorBracketMatch.background': '#3d59a166',
        'editorBracketMatch.border': '#3d59a1',
    },
};

// Cyber theme: neon green on deep black, matrix-style
const cyberTheme = {
    base: 'vs-dark' as const,
    inherit: true,
    rules: [
        { token: 'comment', foreground: '1a5a1a', fontStyle: 'italic' },
        { token: 'keyword', foreground: '00ff41' },
        { token: 'string', foreground: '00ffcc' },
        { token: 'number', foreground: 'ffb800' },
        { token: 'type', foreground: '00d4ff' },
        { token: 'function', foreground: '39ff14' },
        { token: 'variable', foreground: 'e0ffe0' },
        { token: 'constant', foreground: 'ffd000' },
        { token: 'tag', foreground: 'ff0033' },
        { token: 'attribute.name', foreground: '00ffcc' },
        { token: 'attribute.value', foreground: '39ff14' },
        { token: 'delimiter', foreground: '00e5ff' },
        { token: 'operator', foreground: '00e5ff' },
    ],
    colors: {
        'editor.background': '#0a0e17',
        'editor.foreground': '#e0ffe0',
        'editorLineNumber.foreground': '#1a3a1a',
        'editorLineNumber.activeForeground': '#39ff14',
        'editor.selectionBackground': '#1a3a1a',
        'editor.lineHighlightBackground': '#0d1a0d',
        'editorCursor.foreground': '#00ff41',
        'editorWhitespace.foreground': '#1a2a1a',
        'editorIndentGuide.background': '#1a2a1a',
        'editor.selectionHighlightBackground': '#1a4a1a',
        'editorBracketMatch.background': '#1a4a1a66',
        'editorBracketMatch.border': '#00ff41',
    },
};

// True Dark theme: GitHub-style neutral dark, no blue tint in chrome
const truedarkTheme = {
    base: 'vs-dark' as const,
    inherit: true,
    rules: [
        { token: 'comment', foreground: '8b949e', fontStyle: 'italic' },
        { token: 'keyword', foreground: 'ff7b72' },
        { token: 'string', foreground: 'a5d6ff' },
        { token: 'number', foreground: '79c0ff' },
        { token: 'type', foreground: 'ffa657' },
        { token: 'function', foreground: 'd2a8ff' },
        { token: 'variable', foreground: 'e6edf3' },
        { token: 'constant', foreground: '79c0ff' },
        { token: 'tag', foreground: '7ee787' },
        { token: 'attribute.name', foreground: '79c0ff' },
        { token: 'attribute.value', foreground: 'a5d6ff' },
        { token: 'delimiter', foreground: 'e6edf3' },
        { token: 'operator', foreground: 'ff7b72' },
    ],
    colors: {
        'editor.background': '#0d1117',
        'editor.foreground': '#e6edf3',
        'editorLineNumber.foreground': '#6e7681',
        'editorLineNumber.activeForeground': '#e6edf3',
        'editor.selectionBackground': '#264f78',
        'editor.lineHighlightBackground': '#161b22',
        'editorCursor.foreground': '#e6edf3',
        'editorWhitespace.foreground': '#21262d',
        'editorIndentGuide.background': '#21262d',
        'editor.selectionHighlightBackground': '#1f6feb44',
        'editorBracketMatch.background': '#1f6feb33',
        'editorBracketMatch.border': '#58a6ff',
    },
};

// Green theme: nature-inspired editor for green lovers
const greenTheme = {
    base: 'vs-dark' as const,
    inherit: true,
    rules: [
        { token: 'comment', foreground: '6b8a78', fontStyle: 'italic' },
        { token: 'keyword', foreground: '22c55e' },
        { token: 'string', foreground: 'a3e635' },
        { token: 'number', foreground: 'f59e0b' },
        { token: 'type', foreground: '34d399' },
        { token: 'function', foreground: '4ade80' },
        { token: 'variable', foreground: 'e8f5ec' },
        { token: 'constant', foreground: 'fbbf24' },
        { token: 'tag', foreground: '16a34a' },
        { token: 'attribute.name', foreground: '34d399' },
        { token: 'attribute.value', foreground: 'a3e635' },
        { token: 'delimiter', foreground: '6ee7b7' },
        { token: 'operator', foreground: '6ee7b7' },
    ],
    colors: {
        'editor.background': '#0f1f17',
        'editor.foreground': '#e8f5ec',
        'editorLineNumber.foreground': '#3a5b4d',
        'editorLineNumber.activeForeground': '#22c55e',
        'editor.selectionBackground': '#18302a',
        'editor.lineHighlightBackground': '#142a20',
        'editorCursor.foreground': '#22c55e',
        'editorWhitespace.foreground': '#1e362c',
        'editorIndentGuide.background': '#1e362c',
        'editor.selectionHighlightBackground': '#16a34a55',
        'editorBracketMatch.background': '#22c55e33',
        'editorBracketMatch.border': '#22c55e',
    },
};

// Ice theme: icy white-blue, light editor
const iceTheme = {
    base: 'vs' as const,
    inherit: true,
    rules: [
        { token: 'comment', foreground: '6b95b5', fontStyle: 'italic' },
        { token: 'keyword', foreground: '0284c7' },
        { token: 'string', foreground: '0f766e' },
        { token: 'number', foreground: 'b45309' },
        { token: 'type', foreground: '0ea5e9' },
        { token: 'function', foreground: '2563eb' },
        { token: 'variable', foreground: '0b2942' },
        { token: 'constant', foreground: 'b45309' },
        { token: 'tag', foreground: '0891b2' },
        { token: 'attribute.name', foreground: '0ea5e9' },
        { token: 'attribute.value', foreground: '0f766e' },
        { token: 'delimiter', foreground: '3b6789' },
        { token: 'operator', foreground: '0284c7' },
    ],
    colors: {
        'editor.background': '#f4f9ff',
        'editor.foreground': '#0b2942',
        'editorLineNumber.foreground': '#9cc0db',
        'editorLineNumber.activeForeground': '#0284c7',
        'editor.selectionBackground': '#cfe7f8',
        'editor.lineHighlightBackground': '#e8f2fc',
        'editorCursor.foreground': '#0ea5e9',
        'editorWhitespace.foreground': '#cfe2f0',
        'editorIndentGuide.background': '#d6e8f8',
        'editor.selectionHighlightBackground': '#bae0f7',
        'editorBracketMatch.background': '#bae0f766',
        'editorBracketMatch.border': '#0ea5e9',
    },
};

// Red Lava theme: molten lava red on near-black
const redhorseTheme = {
    base: 'vs-dark' as const,
    inherit: true,
    rules: [
        { token: 'comment', foreground: 'b08488', fontStyle: 'italic' },
        { token: 'keyword', foreground: 'db282e' },
        { token: 'string', foreground: 'eb8589' },
        { token: 'number', foreground: 'ffcd00' },
        { token: 'type', foreground: 'e85055' },
        { token: 'function', foreground: 'db282e' },
        { token: 'variable', foreground: 'ffffff' },
        { token: 'constant', foreground: 'ffcd00' },
        { token: 'tag', foreground: 'f23b41' },
        { token: 'attribute.name', foreground: 'e85055' },
        { token: 'attribute.value', foreground: 'eb8589' },
        { token: 'delimiter', foreground: 'f1d6d8' },
        { token: 'operator', foreground: 'db282e' },
    ],
    colors: {
        'editor.background': '#120406',
        'editor.foreground': '#ffffff',
        'editorLineNumber.foreground': '#5a2a2a',
        'editorLineNumber.activeForeground': '#db282e',
        'editor.selectionBackground': '#3a1414',
        'editor.lineHighlightBackground': '#1f0709',
        'editorCursor.foreground': '#db282e',
        'editorWhitespace.foreground': '#3a1a1a',
        'editorIndentGuide.background': '#3a1a1a',
        'editor.selectionHighlightBackground': '#5a1a1a55',
        'editorBracketMatch.background': '#db282e33',
        'editorBracketMatch.border': '#db282e',
    },
};

type EditorTheme = 'vs' | 'vs-dark' | 'tokyo-night' | 'cyber' | 'truedark' | 'green' | 'ice' | 'redhorse';

interface CodeEditorProps {
    file: PreviewFile | null;
    onSave: (content: string) => Promise<void>;
    onClose: () => void;
    className?: string;
    /** Monaco theme: 'vs' (light), 'vs-dark', or 'tokyo-night' */
    theme?: EditorTheme;
    /** Send selected code to AeroAgent AI chat */
    onAskAgent?: (code: string, fileName: string) => void;
    /** Report unsaved buffer state to host (e.g. File > Quit guard, 7AWzYY) */
    onDirtyChange?: (dirty: boolean) => void;
    /** Lock editor mutations while app quit is committing (review 6213152952). */
    editingLocked?: boolean;
    /** Live synchronous lock check paired with `editingLocked`. */
    isEditingLocked?: () => boolean;
}

export const CodeEditor: React.FC<CodeEditorProps> = ({
    file,
    onSave,
    onClose,
    className = '',
    theme: themeProp = 'tokyo-night',
    onAskAgent,
    onDirtyChange,
    editingLocked = false,
    isEditingLocked,
}) => {
    const t = useTranslation();
    const editorRef = useRef<any>(null);
    const monacoRef = useRef<any>(null);
    const containerRef = useRef<HTMLDivElement>(null);
    const onAskAgentRef = useRef(onAskAgent);
    const onDirtyChangeRef = useRef(onDirtyChange);
    const editingLockedRef = useRef(editingLocked);
    const isEditingLockedRef = useRef(isEditingLocked);
    const revertingLockedEditRef = useRef(false);
    const fileRef = useRef(file);
    const handleSaveRef = useRef<() => Promise<void>>(async () => { /* set after declaration */ });
    // Monaco IDisposable handles: every `addAction`, `defineTheme`, and
    // `onDidChangeX` returns one. Previously these were discarded and the
    // theme registry plus action closures leaked on every remount; on
    // unmount we call `.dispose()` on each.
    const disposablesRef = useRef<Array<{ dispose: () => void }>>([]);
    const [isSaving, setIsSaving] = useState(false);
    const [hasChanges, setHasChanges] = useState(false);
    const [originalContent, setOriginalContent] = useState(file?.content ?? '');
    // Synchronous ref mirror of the accepted baseline so Monaco's synchronous
    // onChange callback during controlled file switches and editor-reload
    // never reverts the new content back to a stale baseline while quit-locked
    // (7AaEWv, 7AaEWx). Updated in useLayoutEffect (before Monaco's useEffect)
    // with zero ref writes during render.
    const originalContentRef = useRef(file?.content ?? '');
    const programmaticUpdateRef = useRef(false);
    const currentControlledKey = file ? `${file.isRemote ? 'r' : 'l'}:${file.path || file.name}` : null;
    const currentControlledContent = file?.content ?? '';
    const theme = themeProp; // Use prop directly

    const updateHasChanges = (dirty: boolean) => {
        setHasChanges(dirty);
        onDirtyChangeRef.current?.(dirty);
    };

    const isLocked = () => Boolean(editingLockedRef.current || isEditingLockedRef.current?.());

    // Keep refs in sync so Monaco closure always has latest values
    useEffect(() => {
        onAskAgentRef.current = onAskAgent;
        onDirtyChangeRef.current = onDirtyChange;
        editingLockedRef.current = editingLocked;
        isEditingLockedRef.current = isEditingLocked;
        fileRef.current = file;
        editorRef.current?.updateOptions?.({ readOnly: Boolean(editingLocked) });
    }, [onAskAgent, onDirtyChange, editingLocked, isEditingLocked, file]);

    // Sync baseline ref before child useEffect (Monaco value sync) and reset
    // dirty state when the open file changes (7AaEWv).
    useLayoutEffect(() => {
        originalContentRef.current = currentControlledContent;
    }, [currentControlledKey, currentControlledContent]);

    useEffect(() => {
        const editor = editorRef.current;
        // When switching from a dirty buffer to another file whose initial
        // content happens to equal the previous file's initial `value` prop,
        // `@monaco-editor/react` sees an unchanged `value` prop and skips
        // updating Monaco. Sync the model explicitly before clearing dirty
        // state so stale unsaved edits never leak into the new file (7Aa1RB).
        if (editor && editor.getValue() !== currentControlledContent) {
            programmaticUpdateRef.current = true;
            try {
                editor.setValue(currentControlledContent);
            } finally {
                programmaticUpdateRef.current = false;
            }
        }
        setOriginalContent(currentControlledContent);
        setHasChanges(false);
        onDirtyChangeRef.current?.(false);
    }, [currentControlledKey, currentControlledContent]);

    // Sync dirty state when the open file changes or the editor unmounts.
    useEffect(() => {
        onDirtyChangeRef.current?.(file ? hasChanges : false);
    }, [file, hasChanges]);
    useEffect(() => {
        return () => {
            onDirtyChangeRef.current?.(false);
        };
    }, []);

    const handleEditorDidMount: OnMount = (editor, monaco) => {
        editorRef.current = editor;
        monacoRef.current = monaco;

        // Define custom themes
        monaco.editor.defineTheme('tokyo-night', tokyoNightTheme);
        monaco.editor.defineTheme('cyber', cyberTheme);
        monaco.editor.defineTheme('truedark', truedarkTheme);
        monaco.editor.defineTheme('green', greenTheme);
        monaco.editor.defineTheme('ice', iceTheme);
        monaco.editor.defineTheme('redhorse', redhorseTheme as any);
        monaco.editor.setTheme(theme);

        if (file) {
            originalContentRef.current = file.content;
            setOriginalContent(file.content);
        }

        // "Ask AeroAgent" context menu action: capture the IDisposable so
        // we can clean it up on unmount, preventing duplicate actions from
        // accumulating across remounts.
        const askAction = editor.addAction({
            id: 'ask-aeroagent',
            label: t('ai.askAgent'),
            contextMenuGroupId: '9_aeroagent',
            contextMenuOrder: 1,
            keybindings: [monaco.KeyMod.CtrlCmd | monaco.KeyMod.Shift | monaco.KeyCode.KeyA],
            run: (ed) => {
                const selection = ed.getSelection();
                const selectedText = selection ? ed.getModel()?.getValueInRange(selection) : '';
                const code = selectedText || ed.getValue();
                const fileName = fileRef.current?.name || 'unknown';
                if (onAskAgentRef.current) {
                    onAskAgentRef.current(code, fileName);
                }
            },
        });
        if (askAction) {
            disposablesRef.current.push(askAction);
        }

        // Ctrl+S: save the current file. Registered as a Monaco action so the
        // global keyboard-shortcuts hook (which guards .monaco-editor focus by
        // design) does not need to relay it. Reads handleSaveRef so the closure
        // always sees the latest props (onSave, originalContent).
        const saveAction = editor.addAction({
            id: 'aeroftp-save',
            label: t('devtools.editorPanel.save'),
            keybindings: [monaco.KeyMod.CtrlCmd | monaco.KeyCode.KeyS],
            run: () => {
                if (!isLocked()) {
                    void handleSaveRef.current();
                }
            },
        });
        if (saveAction) {
            disposablesRef.current.push(saveAction);
        }

        // Force layout update after mount to fix rendering issues
        setTimeout(() => {
            editor.layout();
            editor.focus();
        }, 100);
    };

    // Dispose Monaco resources on unmount. The editor itself is disposed by
    // @monaco-editor/react, but IDisposables returned by `addAction` et al.
    // belong to us.
    useEffect(() => {
        return () => {
            for (const d of disposablesRef.current) {
                try { d.dispose(); } catch { /* noop */ }
            }
            disposablesRef.current = [];
        };
    }, []);

    // Force layout update when container might have changed
    useEffect(() => {
        const editor = editorRef.current;
        if (editor) {
            // Small delay to ensure container is fully rendered
            const timer = setTimeout(() => {
                editor.layout();
            }, 50);
            return () => clearTimeout(timer);
        }
    }, [file]);

    // Apply theme when changed with layout refresh
    useEffect(() => {
        if (monacoRef.current && editorRef.current) {
            monacoRef.current.editor.setTheme(theme);
            // Force layout update after theme change
            setTimeout(() => {
                editorRef.current?.layout();
            }, 50);
        }
    }, [theme]);

    // Listen for editor-insert events from AeroAgent code block actions
    useEffect(() => {
        const handleEditorInsert = (e: Event) => {
            if (isLocked()) return;
            const { code } = (e as CustomEvent).detail;
            const editor = editorRef.current;
            const monaco = monacoRef.current;
            if (!editor || !monaco || !code) return;

            const position = editor.getPosition();
            if (position) {
                editor.executeEdits('aeroagent-insert', [{
                    range: new monaco.Range(position.lineNumber, position.column, position.lineNumber, position.column),
                    text: code,
                    forceMoveMarkers: true,
                }]);
                editor.focus();
            }
        };

        window.addEventListener('editor-insert', handleEditorInsert);
        return () => window.removeEventListener('editor-insert', handleEditorInsert);
    }, []);

    // ResizeObserver for container size changes
    useEffect(() => {
        const container = containerRef.current;
        if (!container) return;

        const resizeObserver = new ResizeObserver(() => {
            // Read ref inside callback: not the stale closure value
            const ed = editorRef.current;
            if (ed) {
                requestAnimationFrame(() => {
                    ed.layout();
                });
            }
        });

        resizeObserver.observe(container);
        return () => resizeObserver.disconnect();
    }, []);

    // Listen for editor-reload events (from Agent -> Monaco live sync)
    useEffect(() => {
        const handleReload = (e: Event) => {
            const { path, content } = (e as CustomEvent).detail;
            if (!file || !path) return;

            // Check if this reload is for the currently open file
            if (editorPathsMatch(path, file.path || file.name, !!file.isRemote)) {
                const editor = editorRef.current;
                if (editor) {
                    // Save cursor position
                    const position = editor.getPosition();
                    // Update baseline before setValue so Monaco's synchronous
                    // onChange never treats an accepted reload as a locked
                    // user edit (7AaEWx).
                    originalContentRef.current = content;
                    programmaticUpdateRef.current = true;
                    try {
                        editor.setValue(content);
                    } finally {
                        programmaticUpdateRef.current = false;
                    }
                    setOriginalContent(content);
                    updateHasChanges(false);
                    // Restore cursor position
                    if (position) {
                        editor.setPosition(position);
                        editor.revealPositionInCenter(position);
                    }
                }
            }
        };

        window.addEventListener('editor-reload', handleReload);
        return () => window.removeEventListener('editor-reload', handleReload);
    }, [file]);

    // A code block applied to the open file: it goes into the buffer, left
    // unsaved, so the editor's own save writes it where the file lives (on its
    // server for a remote file), never to a local file with the same path.
    useEffect(() => {
        const matches = (target: EditorBufferTarget) =>
            !!file && target.isRemote === !!file.isRemote
            && editorPathsMatch(target.path, file.path || file.name, !!file.isRemote);
        const handleApply = (e: Event) => {
            if (isLocked()) return;
            const detail = (e as CustomEvent<EditorApplyDetail>).detail;
            const editor = editorRef.current;
            const model = editor?.getModel();
            if (!editor || !model || !matches(detail)) return;
            // One edit over the whole buffer, between undo stops: Ctrl+Z gives
            // back the unsaved edits it replaced. `setValue` cleared the undo
            // history, so an Apply discarded them for good.
            editor.pushUndoStop();
            editor.executeEdits('aeroagent-apply', [{ range: model.getFullModelRange(), text: detail.content }]);
            editor.pushUndoStop();
            updateHasChanges(detail.content !== originalContent);
            detail.accept();
        };
        const handleRead = (e: Event) => {
            const detail = (e as CustomEvent<EditorReadDetail>).detail;
            const editor = editorRef.current;
            if (!editor || !matches(detail)) return;
            detail.reply(editor.getValue());
        };
        window.addEventListener(EDITOR_APPLY_EVENT, handleApply);
        window.addEventListener(EDITOR_READ_EVENT, handleRead);
        return () => {
            window.removeEventListener(EDITOR_APPLY_EVENT, handleApply);
            window.removeEventListener(EDITOR_READ_EVENT, handleRead);
        };
    }, [file, originalContent]);

    const handleChange = (value: string | undefined) => {
        if (revertingLockedEditRef.current || programmaticUpdateRef.current) return;
        const baseline = originalContentRef.current;
        if (isLocked()) {
            // Reject edits typed while quit is committing so no unsaved edit
            // can be accepted and silently discarded on exit (review 6213152952).
            const editor = editorRef.current;
            if (editor && value !== baseline) {
                revertingLockedEditRef.current = true;
                try {
                    editor.setValue(baseline);
                } finally {
                    revertingLockedEditRef.current = false;
                }
            }
            updateHasChanges(false);
            return;
        }
        if (value !== undefined && value !== baseline) {
            updateHasChanges(true);
        } else {
            updateHasChanges(false);
        }
    };

    const handleSave = async () => {
        if (!editorRef.current) return;

        const content = editorRef.current.getValue();
        setIsSaving(true);

        try {
            await onSave(content);
            if (typeof originalContentRef !== 'undefined') {
                originalContentRef.current = content;
            }
            setOriginalContent(content);
            // If the user typed while `onSave` was pending, only `content` was
            // saved: keep the buffer marked modified so File > Quit does not
            // discard newer unsaved edits (Greptile 7AXqT1).
            const stillDirty =
                typeof editorRef.current?.getValue === 'function'
                    ? editorRef.current.getValue() !== content
                    : false;
            setHasChanges(stillDirty);
            if (typeof onDirtyChangeRef !== 'undefined') {
                onDirtyChangeRef.current?.(stillDirty);
            }
        } catch {
            // Refused or failed (the caller has said why): the buffer is
            // still not saved, so it stays marked modified.
        } finally {
            setIsSaving(false);
        }
    };

    // Keep the ref in sync so the Monaco Ctrl+S addAction closure always
    // sees the latest handleSave (which closes over the latest onSave prop
    // and originalContent).
    useEffect(() => {
        handleSaveRef.current = handleSave;
    });

    const handleReset = () => {
        if (editorRef.current && originalContent) {
            editorRef.current.setValue(originalContent);
            updateHasChanges(false);
        }
    };

    const language = file ? getFileLanguage(file.name) : 'text';

    // Map fallback names to Monaco language IDs
    const monacoLanguage = (lang: string): string => lang === 'text' ? 'plaintext' : lang;

    if (!file) {
        return (
            <div className={`flex flex-col items-center justify-center h-full text-gray-400 ${className}`}>
                <FileCode size={48} className="mb-3 opacity-30" />
                <p>{t('devtools.editorPanel.noFileSelected')}</p>
                <p className="text-sm mt-1">{t('devtools.editorPanel.emptyState')}</p>
            </div>
        );
    }

    // Theme-aware header styling
    const isLightTheme = theme === 'vs';
    const headerBg = isLightTheme ? 'bg-gray-100' : 'bg-gray-800';
    const headerBorder = isLightTheme ? 'border-gray-300' : 'border-gray-700';
    const headerText = isLightTheme ? 'text-gray-700' : 'text-gray-300';
    const buttonBg = isLightTheme ? 'bg-gray-200 hover:bg-gray-300' : 'bg-gray-700 hover:bg-gray-600';
    const hoverBg = isLightTheme ? 'hover:bg-gray-200' : 'hover:bg-gray-700';

    return (
        <div className={`flex flex-col h-full ${className}`}>
            {/* Editor Header */}
            <div className={`flex items-center justify-between px-4 py-2 ${headerBg} border-b ${headerBorder}`}>
                <div className={`flex items-center gap-2 text-sm ${headerText}`}>
                    <FileCode size={14} />
                    <span className="font-medium">{file.name}</span>
                    {hasChanges && <span className="text-yellow-500">• {t('common.modified')}</span>}
                    {file.isRemote && <span className="text-blue-500 ml-2">{t('preview.common.remote')}</span>}
                </div>

                <div className="flex items-center gap-2">
                    <button
                        onClick={handleReset}
                        disabled={editingLocked || !hasChanges}
                        className={`flex items-center gap-1 px-2 py-1 text-xs ${buttonBg} disabled:opacity-50 disabled:cursor-not-allowed rounded transition-colors`}
                        title={t('devtools.editorPanel.resetChanges')}
                    >
                        <RotateCcw size={12} />
                        {t('devtools.editorPanel.reset')}
                    </button>
                    <button
                        onClick={() => { if (!isLocked()) void handleSave(); }}
                        disabled={editingLocked || !hasChanges || isSaving}
                        className="flex items-center gap-1 px-3 py-1 text-xs bg-green-600 hover:bg-green-500 disabled:opacity-50 disabled:cursor-not-allowed text-white rounded transition-colors"
                        title={`${t('devtools.editorPanel.save')} (Ctrl+S)`}
                    >
                        <Save size={12} />
                        {isSaving ? t('devtools.editorPanel.saving') : t('devtools.editorPanel.save')}
                    </button>
                    <button
                        onClick={onClose}
                        className={`p-1 ${hoverBg} rounded transition-colors`}
                        title={t('devtools.editorPanel.closeEditor')}
                    >
                        <X size={14} />
                    </button>
                </div>
            </div>

            {/* Monaco Editor */}
            <div ref={containerRef} className="flex-1" style={{ minHeight: 0 }}>
                <Editor
                    height="100%"
                    language={monacoLanguage(language)}
                    value={file.content}
                    theme={theme}
                    onMount={handleEditorDidMount}
                    onChange={handleChange}
                    loading={
                        <div className="flex flex-col items-center justify-center h-full gap-3">
                            <GridSpinner size={28} className="text-blue-400" />
                            <span className="text-xs text-gray-400">{t('devtools.editorPanel.loading')}</span>
                        </div>
                    }
                    options={{
                        readOnly: Boolean(editingLocked),
                        fontSize: 13,
                        fontFamily: "'JetBrains Mono', 'Fira Code', 'Cascadia Code', 'Consolas', 'Courier New', monospace",
                        minimap: { enabled: true, scale: 0.8 },
                        scrollBeyondLastLine: false,
                        wordWrap: 'on',
                        lineNumbers: 'on',
                        renderWhitespace: 'selection',
                        tabSize: 2,
                        insertSpaces: true,
                        automaticLayout: true,
                        folding: true,
                        formatOnPaste: true,
                        bracketPairColorization: { enabled: true },
                        padding: { top: 8, bottom: 8 },
                    }}
                />
            </div>
        </div>
    );
};

export default CodeEditor;

