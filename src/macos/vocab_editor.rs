//! Native macOS `NSWindow` editor for structured 3-component custom vocabulary entries
//! (correct word, commonly misspelled variations, and definition/description).

use crate::asr::gemini_live::GEMINI_MAX_CUSTOM_VOCABULARY;
use crate::settings::{self, VocabularyEntry};
use dispatch2::DispatchQueue;
use objc2::rc::Retained;
use objc2::runtime::ProtocolObject;
use objc2::{DefinedClass, MainThreadMarker, MainThreadOnly, define_class, msg_send, sel};
use objc2_app_kit::{
    NSApplication, NSBackingStoreType, NSBezelStyle, NSBorderType, NSBox, NSBoxType, NSButton,
    NSColor, NSControlTextEditingDelegate, NSEventModifierFlags, NSFont, NSLineBreakMode,
    NSScrollView, NSTableCellView, NSTableColumn, NSTableColumnResizingOptions, NSTableView,
    NSTableViewDataSource, NSTableViewDelegate, NSTextAlignment, NSTextField,
    NSUserInterfaceItemIdentification, NSView, NSWindow, NSWindowDelegate, NSWindowStyleMask,
};
use objc2_foundation::{
    NSIndexSet, NSInteger, NSNotification, NSObject, NSObjectProtocol, NSPoint, NSRect, NSSize,
    NSString,
};
use std::cell::{Cell, RefCell};

const WINDOW_WIDTH: f64 = 660.0;
const WINDOW_HEIGHT: f64 = 524.0;
const PAD: f64 = 18.0;

const COL_WORD: &str = "word";
const COL_MISSPELLINGS: &str = "misspellings";
const COL_DESCRIPTION: &str = "description";

type OnSaveCallback = Box<dyn FnOnce(Vec<VocabularyEntry>) + Send + 'static>;

#[derive(Debug, PartialEq, Eq)]
enum ApplyOutcome {
    Added { index: usize },
    Updated { index: usize, word: String },
    EmptyWord,
    DuplicateConflict { existing_index: usize, word: String },
    LimitReached,
}

/// Pure form-submission state transition for adding or updating a vocabulary entry.
fn apply_form_entry(
    entries: &mut Vec<VocabularyEntry>,
    selected: Option<usize>,
    raw_word: &str,
    raw_misspellings: &str,
    raw_description: &str,
    max_terms: usize,
) -> ApplyOutcome {
    let word = raw_word.trim();
    if word.is_empty() {
        return ApplyOutcome::EmptyWord;
    }

    let parsed_misspellings = settings::parse_misspellings_input(raw_misspellings);
    let misspellings = settings::normalize_misspellings(word, &parsed_misspellings);
    let description = settings::normalize_vocabulary_description(raw_description);
    let entry = VocabularyEntry::new(word, misspellings, description);
    let key = word.to_lowercase();

    if let Some(idx) = selected
        && idx < entries.len()
    {
        if let Some(dup_idx) = entries
            .iter()
            .enumerate()
            .find(|(i, existing)| *i != idx && existing.word.to_lowercase() == key)
            .map(|(i, _)| i)
        {
            return ApplyOutcome::DuplicateConflict {
                existing_index: dup_idx,
                word: entries[dup_idx].word.clone(),
            };
        }
        let updated_word = entry.word.clone();
        entries[idx] = entry;
        return ApplyOutcome::Updated {
            index: idx,
            word: updated_word,
        };
    }

    // Adding new entry: if a case-insensitive match already exists, update it in place.
    if let Some(existing_idx) = entries
        .iter()
        .position(|existing| existing.word.to_lowercase() == key)
    {
        let updated_word = entry.word.clone();
        entries[existing_idx] = entry;
        return ApplyOutcome::Updated {
            index: existing_idx,
            word: updated_word,
        };
    }

    if entries.len() >= max_terms {
        return ApplyOutcome::LimitReached;
    }

    entries.push(entry);
    ApplyOutcome::Added {
        index: entries.len() - 1,
    }
}

/// Pure helper run when clicking Save: auto-applies any pending non-empty `word` in the form
/// so a user who types an entry and clicks Save directly never loses it.
fn commit_pending_on_save(
    entries: &mut Vec<VocabularyEntry>,
    selected: Option<usize>,
    raw_word: &str,
    raw_misspellings: &str,
    raw_description: &str,
    max_terms: usize,
) -> Result<(), ApplyOutcome> {
    if raw_word.trim().is_empty() {
        return Ok(());
    }
    match apply_form_entry(
        entries,
        selected,
        raw_word,
        raw_misspellings,
        raw_description,
        max_terms,
    ) {
        ApplyOutcome::Added { .. } | ApplyOutcome::Updated { .. } => Ok(()),
        err => Err(err),
    }
}

struct VocabEditorIvars {
    entries: RefCell<Vec<VocabularyEntry>>,
    selected_row: Cell<Option<usize>>,
    window: RefCell<Option<Retained<NSWindow>>>,
    table_view: RefCell<Option<Retained<NSTableView>>>,
    count_label: RefCell<Option<Retained<NSTextField>>>,
    word_field: RefCell<Option<Retained<NSTextField>>>,
    misspellings_field: RefCell<Option<Retained<NSTextField>>>,
    description_field: RefCell<Option<Retained<NSTextField>>>,
    status_label: RefCell<Option<Retained<NSTextField>>>,
    apply_btn: RefCell<Option<Retained<NSButton>>>,
    remove_btn: RefCell<Option<Retained<NSButton>>>,
    on_save: RefCell<Option<OnSaveCallback>>,
}

struct VocabEditorHandle {
    window: Retained<NSWindow>,
    /// Retained to keep the Objective-C delegate/target alive while the window is open.
    _controller: Retained<ViboVocabEditorController>,
}

thread_local! {
    static VOCAB_EDITOR: RefCell<Option<VocabEditorHandle>> = const { RefCell::new(None) };
}

define_class!(
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    #[name = "ViboVocabEditorController"]
    #[ivars = VocabEditorIvars]
    struct ViboVocabEditorController;

    unsafe impl NSObjectProtocol for ViboVocabEditorController {}

    unsafe impl NSControlTextEditingDelegate for ViboVocabEditorController {}

    unsafe impl NSTableViewDataSource for ViboVocabEditorController {
        #[unsafe(method(numberOfRowsInTableView:))]
        fn number_of_rows(&self, _table_view: &NSTableView) -> NSInteger {
            self.ivars().entries.borrow().len() as NSInteger
        }
    }

    unsafe impl NSTableViewDelegate for ViboVocabEditorController {
        #[unsafe(method_id(tableView:viewForTableColumn:row:))]
        fn view_for_table_column(
            &self,
            table_view: &NSTableView,
            table_column: Option<&NSTableColumn>,
            row: NSInteger,
        ) -> Option<Retained<NSView>> {
            self.build_table_cell(table_view, table_column, row)
        }

        #[unsafe(method(tableViewSelectionDidChange:))]
        fn selection_did_change(&self, _notification: &NSNotification) {
            self.sync_form_from_selection();
        }
    }

    unsafe impl NSWindowDelegate for ViboVocabEditorController {
        #[unsafe(method(windowWillClose:))]
        fn window_will_close(&self, _notification: &NSNotification) {
            self.detach_delegates();
            VOCAB_EDITOR.with(|slot| {
                *slot.borrow_mut() = None;
            });
        }
    }

    impl ViboVocabEditorController {
        #[unsafe(method(onApplyEntry:))]
        fn on_apply_entry(&self, _sender: Option<&NSObject>) {
            let (raw_word, raw_misspellings, raw_description) = self.read_form_fields();
            let selected = self.ivars().selected_row.get();
            let outcome = {
                let mut entries = self.ivars().entries.borrow_mut();
                apply_form_entry(
                    &mut entries,
                    selected,
                    &raw_word,
                    &raw_misspellings,
                    &raw_description,
                    GEMINI_MAX_CUSTOM_VOCABULARY,
                )
            };

            match outcome {
                ApplyOutcome::Added { index } => {
                    self.reload_table_and_count();
                    self.clear_selection_and_form();
                    let word = self
                        .ivars()
                        .entries
                        .borrow()
                        .get(index)
                        .map(|e| e.word.clone())
                        .unwrap_or_default();
                    self.set_status(&format!("Added \"{word}\"."), false);
                    self.focus_word_field();
                }
                ApplyOutcome::Updated { index, word } => {
                    self.reload_table_and_count();
                    self.select_row(index);
                    self.set_status(&format!("Updated \"{word}\"."), false);
                }
                ApplyOutcome::EmptyWord => {
                    self.set_status("Correct Word is required.", true);
                    self.focus_word_field();
                }
                ApplyOutcome::DuplicateConflict {
                    existing_index,
                    word,
                } => {
                    self.set_status(
                        &format!(
                            "\"{word}\" already exists at row {}.",
                            existing_index + 1
                        ),
                        true,
                    );
                    self.focus_word_field();
                }
                ApplyOutcome::LimitReached => {
                    self.set_status(
                        &format!(
                            "Maximum of {GEMINI_MAX_CUSTOM_VOCABULARY} vocabulary entries reached."
                        ),
                        true,
                    );
                }
            }
        }

        #[unsafe(method(onClearForm:))]
        fn on_clear_form(&self, _sender: Option<&NSObject>) {
            self.clear_selection_and_form();
            self.set_status("", false);
            self.focus_word_field();
        }

        #[unsafe(method(onRemoveEntry:))]
        fn on_remove_entry(&self, _sender: Option<&NSObject>) {
            let Some(idx) = self.ivars().selected_row.get() else {
                return;
            };
            let removed_word = {
                let mut entries = self.ivars().entries.borrow_mut();
                if idx >= entries.len() {
                    return;
                }
                entries.remove(idx).word
            };
            self.reload_table_and_count();
            self.clear_selection_and_form();
            self.set_status(&format!("Removed \"{removed_word}\"."), false);
            self.focus_word_field();
        }

        #[unsafe(method(onSave:))]
        fn on_save(&self, _sender: Option<&NSObject>) {
            let (raw_word, raw_misspellings, raw_description) = self.read_form_fields();
            let selected = self.ivars().selected_row.get();
            let commit_result = {
                let mut entries = self.ivars().entries.borrow_mut();
                commit_pending_on_save(
                    &mut entries,
                    selected,
                    &raw_word,
                    &raw_misspellings,
                    &raw_description,
                    GEMINI_MAX_CUSTOM_VOCABULARY,
                )
            };

            if let Err(err) = commit_result {
                match err {
                    ApplyOutcome::DuplicateConflict {
                        existing_index,
                        word,
                    } => {
                        self.set_status(
                            &format!(
                                "\"{word}\" already exists at row {}. Resolve before saving.",
                                existing_index + 1
                            ),
                            true,
                        );
                    }
                    ApplyOutcome::LimitReached => {
                        self.set_status(
                            &format!(
                                "Maximum of {GEMINI_MAX_CUSTOM_VOCABULARY} vocabulary entries reached."
                            ),
                            true,
                        );
                    }
                    _ => {}
                }
                return;
            }

            let final_entries = settings::normalize_custom_vocabulary(
                &self.ivars().entries.borrow(),
                GEMINI_MAX_CUSTOM_VOCABULARY,
            );
            if let Some(cb) = self.ivars().on_save.borrow_mut().take() {
                cb(final_entries);
            }
            self.close_window();
        }

        #[unsafe(method(onCancel:))]
        fn on_cancel(&self, _sender: Option<&NSObject>) {
            self.close_window();
        }
    }
);

impl ViboVocabEditorController {
    fn new(
        mtm: MainThreadMarker,
        entries: Vec<VocabularyEntry>,
        on_save: OnSaveCallback,
    ) -> Retained<Self> {
        let this = mtm.alloc::<Self>().set_ivars(VocabEditorIvars {
            entries: RefCell::new(entries),
            selected_row: Cell::new(None),
            window: RefCell::new(None),
            table_view: RefCell::new(None),
            count_label: RefCell::new(None),
            word_field: RefCell::new(None),
            misspellings_field: RefCell::new(None),
            description_field: RefCell::new(None),
            status_label: RefCell::new(None),
            apply_btn: RefCell::new(None),
            remove_btn: RefCell::new(None),
            on_save: RefCell::new(Some(on_save)),
        });
        unsafe { msg_send![super(this), init] }
    }

    fn build_table_cell(
        &self,
        table_view: &NSTableView,
        table_column: Option<&NSTableColumn>,
        row: NSInteger,
    ) -> Option<Retained<NSView>> {
        let mtm = MainThreadMarker::from(self);
        let col = table_column?;
        let col_id = col.identifier();
        let col_key = col_id.to_string();

        let entries = self.ivars().entries.borrow();
        let entry = entries.get(usize::try_from(row).ok()?)?;
        let text = match col_key.as_str() {
            COL_WORD => entry.word.clone(),
            COL_MISSPELLINGS => settings::format_misspellings_input(&entry.misspellings),
            COL_DESCRIPTION => entry.description.clone(),
            _ => String::new(),
        };

        let cell_view = unsafe { table_view.makeViewWithIdentifier_owner(&col_id, None) }
            .and_then(|v| v.downcast::<NSTableCellView>().ok())
            .unwrap_or_else(|| make_table_cell_view(mtm, &col_id, col_key == COL_WORD));

        if let Some(tf) = unsafe { cell_view.textField() } {
            tf.setStringValue(&NSString::from_str(&text));
        }
        Some(cell_view.into_super())
    }

    fn read_form_fields(&self) -> (String, String, String) {
        let word = self
            .ivars()
            .word_field
            .borrow()
            .as_ref()
            .map(|f| f.stringValue().to_string())
            .unwrap_or_default();
        let misspellings = self
            .ivars()
            .misspellings_field
            .borrow()
            .as_ref()
            .map(|f| f.stringValue().to_string())
            .unwrap_or_default();
        let description = self
            .ivars()
            .description_field
            .borrow()
            .as_ref()
            .map(|f| f.stringValue().to_string())
            .unwrap_or_default();
        (word, misspellings, description)
    }

    fn set_form_fields(&self, word: &str, misspellings: &str, description: &str) {
        if let Some(f) = self.ivars().word_field.borrow().as_ref() {
            f.setStringValue(&NSString::from_str(word));
        }
        if let Some(f) = self.ivars().misspellings_field.borrow().as_ref() {
            f.setStringValue(&NSString::from_str(misspellings));
        }
        if let Some(f) = self.ivars().description_field.borrow().as_ref() {
            f.setStringValue(&NSString::from_str(description));
        }
    }

    fn set_status(&self, msg: &str, is_error: bool) {
        if let Some(label) = self.ivars().status_label.borrow().as_ref() {
            label.setStringValue(&NSString::from_str(msg));
            let color = if is_error {
                NSColor::systemRedColor()
            } else {
                NSColor::secondaryLabelColor()
            };
            label.setTextColor(Some(&color));
        }
    }

    fn focus_word_field(&self) {
        if let (Some(win), Some(field)) = (
            self.ivars().window.borrow().as_ref(),
            self.ivars().word_field.borrow().as_ref(),
        ) {
            let _ = win.makeFirstResponder(Some(field));
        }
    }

    fn reload_table_and_count(&self) {
        if let Some(table) = self.ivars().table_view.borrow().as_ref() {
            table.reloadData();
        }
        let count = self.ivars().entries.borrow().len();
        if let Some(label) = self.ivars().count_label.borrow().as_ref() {
            let suffix = if count == 1 { "entry" } else { "entries" };
            label.setStringValue(&NSString::from_str(&format!(
                "{count} / {GEMINI_MAX_CUSTOM_VOCABULARY} {suffix}"
            )));
        }
    }

    fn select_row(&self, index: usize) {
        if let Some(table) = self.ivars().table_view.borrow().as_ref() {
            let indexes = NSIndexSet::indexSetWithIndex(index);
            table.selectRowIndexes_byExtendingSelection(&indexes, false);
            table.scrollRowToVisible(index as NSInteger);
        }
        self.sync_form_from_selection();
    }

    fn clear_selection_and_form(&self) {
        if let Some(table) = self.ivars().table_view.borrow().as_ref() {
            unsafe { table.deselectAll(None) };
        }
        self.ivars().selected_row.set(None);
        self.set_form_fields("", "", "");
        self.update_form_button_states(false);
    }

    fn sync_form_from_selection(&self) {
        let row = self
            .ivars()
            .table_view
            .borrow()
            .as_ref()
            .map(|t| t.selectedRow())
            .unwrap_or(-1);

        let selected = usize::try_from(row).ok().and_then(|idx| {
            let entries = self.ivars().entries.borrow();
            entries.get(idx).cloned().map(|entry| (idx, entry))
        });

        match selected {
            Some((idx, entry)) => {
                self.ivars().selected_row.set(Some(idx));
                let miss = settings::format_misspellings_input(&entry.misspellings);
                self.set_form_fields(&entry.word, &miss, &entry.description);
                self.update_form_button_states(true);
                self.set_status("", false);
            }
            None => {
                self.ivars().selected_row.set(None);
                self.set_form_fields("", "", "");
                self.update_form_button_states(false);
            }
        }
    }

    fn update_form_button_states(&self, has_selection: bool) {
        if let Some(btn) = self.ivars().apply_btn.borrow().as_ref() {
            let title = if has_selection { "Update" } else { "Add" };
            btn.setTitle(&NSString::from_str(title));
        }
        if let Some(btn) = self.ivars().remove_btn.borrow().as_ref() {
            btn.setEnabled(has_selection);
        }
    }

    fn detach_delegates(&self) {
        if let Some(table) = self.ivars().table_view.borrow().as_ref() {
            unsafe {
                table.setDataSource(None);
                table.setDelegate(None);
            }
        }
        if let Some(win) = self.ivars().window.borrow().as_ref() {
            win.setDelegate(None);
        }
    }

    fn close_window(&self) {
        if let Some(win) = self.ivars().window.borrow().as_ref() {
            win.close();
        }
    }
}

fn make_label(
    mtm: MainThreadMarker,
    frame: NSRect,
    text: &str,
    font: &NSFont,
    color: Option<&NSColor>,
    alignment: NSTextAlignment,
) -> Retained<NSTextField> {
    let tf = NSTextField::initWithFrame(mtm.alloc(), frame);
    tf.setBezeled(false);
    tf.setDrawsBackground(false);
    tf.setEditable(false);
    tf.setSelectable(false);
    tf.setFont(Some(font));
    if let Some(c) = color {
        tf.setTextColor(Some(c));
    }
    tf.setAlignment(alignment);
    tf.setLineBreakMode(NSLineBreakMode::ByTruncatingTail);
    tf.setStringValue(&NSString::from_str(text));
    tf
}

fn make_input(mtm: MainThreadMarker, frame: NSRect, placeholder: &str) -> Retained<NSTextField> {
    let tf = NSTextField::initWithFrame(mtm.alloc(), frame);
    tf.setBezeled(true);
    tf.setEditable(true);
    tf.setSelectable(true);
    tf.setFont(Some(&NSFont::systemFontOfSize(12.5)));
    tf.setPlaceholderString(Some(&NSString::from_str(placeholder)));
    tf
}

fn make_button(
    mtm: MainThreadMarker,
    frame: NSRect,
    title: &str,
    target: &ViboVocabEditorController,
    action: objc2::runtime::Sel,
) -> Retained<NSButton> {
    let btn = NSButton::initWithFrame(mtm.alloc(), frame);
    btn.setTitle(&NSString::from_str(title));
    btn.setBezelStyle(NSBezelStyle::Push);
    unsafe {
        btn.setTarget(Some(target));
        btn.setAction(Some(action));
    }
    btn
}

fn make_table_cell_view(
    mtm: MainThreadMarker,
    identifier: &NSString,
    is_primary: bool,
) -> Retained<NSTableCellView> {
    let cell = NSTableCellView::initWithFrame(
        mtm.alloc(),
        NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(180.0, 22.0)),
    );
    cell.setIdentifier(Some(identifier));

    let font = if is_primary {
        NSFont::systemFontOfSize(12.5)
    } else {
        NSFont::systemFontOfSize(12.0)
    };
    let color = if is_primary {
        NSColor::labelColor()
    } else {
        NSColor::secondaryLabelColor()
    };

    let tf = make_label(
        mtm,
        NSRect::new(NSPoint::new(4.0, 2.0), NSSize::new(172.0, 18.0)),
        "",
        &font,
        Some(&color),
        NSTextAlignment::Left,
    );
    tf.setAutoresizingMask(objc2_app_kit::NSAutoresizingMaskOptions::ViewWidthSizable);
    cell.addSubview(&tf);
    unsafe { cell.setTextField(Some(&tf)) };
    cell
}

fn make_table_column(
    mtm: MainThreadMarker,
    id: &str,
    title: &str,
    width: f64,
    min_width: f64,
) -> Retained<NSTableColumn> {
    let col = NSTableColumn::initWithIdentifier(mtm.alloc(), &NSString::from_str(id));
    col.setTitle(&NSString::from_str(title));
    col.setWidth(width);
    col.setMinWidth(min_width);
    col.setResizingMask(
        NSTableColumnResizingOptions::AutoresizingMask
            | NSTableColumnResizingOptions::UserResizingMask,
    );
    col
}

/// Opens (or brings to front) the native macOS structured Custom Vocabulary editor window.
pub fn open_custom_vocabulary_editor_on_main(
    current_entries: Vec<VocabularyEntry>,
    on_save: impl FnOnce(Vec<VocabularyEntry>) + Send + 'static,
) {
    DispatchQueue::main().exec_async(move || {
        let Some(mtm) = MainThreadMarker::new() else {
            return;
        };
        let app = NSApplication::sharedApplication(mtm);
        #[allow(deprecated)]
        app.activateIgnoringOtherApps(true);

        // If already open, refresh its focus instead of opening a duplicate window.
        let already_open = VOCAB_EDITOR.with(|slot| {
            if let Some(handle) = slot.borrow().as_ref() {
                handle.window.makeKeyAndOrderFront(None);
                true
            } else {
                false
            }
        });
        if already_open {
            return;
        }

        let normalized =
            settings::normalize_custom_vocabulary(&current_entries, GEMINI_MAX_CUSTOM_VOCABULARY);
        let controller = ViboVocabEditorController::new(mtm, normalized, Box::new(on_save));

        let style = NSWindowStyleMask::Titled | NSWindowStyleMask::Closable;
        let window = unsafe {
            NSWindow::initWithContentRect_styleMask_backing_defer(
                mtm.alloc(),
                NSRect::new(
                    NSPoint::new(0.0, 0.0),
                    NSSize::new(WINDOW_WIDTH, WINDOW_HEIGHT),
                ),
                style,
                NSBackingStoreType::Buffered,
                false,
            )
        };
        window.setTitle(&NSString::from_str("Custom Vocabulary"));
        unsafe { window.setReleasedWhenClosed(false) };
        window.center();

        let Some(content) = window.contentView() else {
            return;
        };
        let inner_w = WINDOW_WIDTH - 2.0 * PAD;

        // Header title, count, and subtitle
        let title_label = make_label(
            mtm,
            NSRect::new(
                NSPoint::new(PAD, WINDOW_HEIGHT - 36.0),
                NSSize::new(400.0, 22.0),
            ),
            "Custom Vocabulary",
            &NSFont::boldSystemFontOfSize(15.0),
            Some(&NSColor::labelColor()),
            NSTextAlignment::Left,
        );
        content.addSubview(&title_label);

        let count_label = make_label(
            mtm,
            NSRect::new(
                NSPoint::new(WINDOW_WIDTH - PAD - 180.0, WINDOW_HEIGHT - 34.0),
                NSSize::new(180.0, 18.0),
            ),
            "",
            &NSFont::systemFontOfSize(12.0),
            Some(&NSColor::secondaryLabelColor()),
            NSTextAlignment::Right,
        );
        content.addSubview(&count_label);

        let subtitle_label = make_label(
            mtm,
            NSRect::new(
                NSPoint::new(PAD, WINDOW_HEIGHT - 58.0),
                NSSize::new(inner_w, 18.0),
            ),
            "Local Mode injects all 3 fields at {{vocabulary}} in the post-processing prompt; Cloud Mode biases on Correct Word.",
            &NSFont::systemFontOfSize(11.5),
            Some(&NSColor::secondaryLabelColor()),
            NSTextAlignment::Left,
        );
        content.addSubview(&subtitle_label);

        // Table inside bordered NSScrollView
        let scroll_frame = NSRect::new(NSPoint::new(PAD, 236.0), NSSize::new(inner_w, 220.0));
        let scroll = NSScrollView::initWithFrame(mtm.alloc(), scroll_frame);
        scroll.setHasVerticalScroller(true);
        scroll.setHasHorizontalScroller(false);
        scroll.setAutohidesScrollers(true);
        scroll.setBorderType(NSBorderType::BezelBorder);

        let table_view = NSTableView::initWithFrame(
            mtm.alloc(),
            NSRect::new(NSPoint::new(0.0, 0.0), scroll.contentSize()),
        );
        table_view.setRowHeight(22.0);
        table_view.setUsesAlternatingRowBackgroundColors(true);
        table_view.setAllowsEmptySelection(true);
        table_view.setAllowsMultipleSelection(false);
        table_view.setColumnAutoresizingStyle(
            objc2_app_kit::NSTableViewColumnAutoresizingStyle::LastColumnOnlyAutoresizingStyle,
        );

        table_view.addTableColumn(&make_table_column(mtm, COL_WORD, "Correct Word", 155.0, 100.0));
        table_view.addTableColumn(&make_table_column(
            mtm,
            COL_MISSPELLINGS,
            "Common Misspellings",
            205.0,
            120.0,
        ));
        table_view.addTableColumn(&make_table_column(
            mtm,
            COL_DESCRIPTION,
            "Description / Definition",
            245.0,
            140.0,
        ));

        let data_source: &ProtocolObject<dyn NSTableViewDataSource> =
            ProtocolObject::from_ref(&*controller);
        let table_delegate: &ProtocolObject<dyn NSTableViewDelegate> =
            ProtocolObject::from_ref(&*controller);
        unsafe {
            table_view.setDataSource(Some(data_source));
            table_view.setDelegate(Some(table_delegate));
        }

        scroll.setDocumentView(Some(&table_view));
        content.addSubview(&scroll);

        // Entry editor box
        let form_box = NSBox::initWithFrame(
            mtm.alloc(),
            NSRect::new(NSPoint::new(PAD, 56.0), NSSize::new(inner_w, 168.0)),
        );
        form_box.setBoxType(NSBoxType::Primary);
        form_box.setTitle(&NSString::from_str("Entry Details"));

        if let Some(box_content) = form_box.contentView() {
            let box_w = box_content.bounds().size.width;
            let label_w = 152.0;
            let field_x = 12.0 + label_w + 8.0;
            let field_w = (box_w - field_x - 12.0).max(200.0);

            let word_lbl = make_label(
                mtm,
                NSRect::new(NSPoint::new(12.0, 108.0), NSSize::new(label_w, 20.0)),
                "Correct Word:",
                &NSFont::systemFontOfSize(12.5),
                Some(&NSColor::labelColor()),
                NSTextAlignment::Right,
            );
            let word_field = make_input(
                mtm,
                NSRect::new(NSPoint::new(field_x, 106.0), NSSize::new(field_w, 24.0)),
                "e.g. Kapitsa",
            );

            let miss_lbl = make_label(
                mtm,
                NSRect::new(NSPoint::new(12.0, 76.0), NSSize::new(label_w, 20.0)),
                "Common Misspellings:",
                &NSFont::systemFontOfSize(12.5),
                Some(&NSColor::labelColor()),
                NSTextAlignment::Right,
            );
            let misspellings_field = make_input(
                mtm,
                NSRect::new(NSPoint::new(field_x, 74.0), NSSize::new(field_w, 24.0)),
                "Comma-separated, e.g. Capitsa, Kapitza",
            );

            let desc_lbl = make_label(
                mtm,
                NSRect::new(NSPoint::new(12.0, 44.0), NSSize::new(label_w, 20.0)),
                "Description / Definition:",
                &NSFont::systemFontOfSize(12.5),
                Some(&NSColor::labelColor()),
                NSTextAlignment::Right,
            );
            let description_field = make_input(
                mtm,
                NSRect::new(NSPoint::new(field_x, 42.0), NSSize::new(field_w, 24.0)),
                "e.g. Local Apple Silicon LLM server",
            );

            // Tab order across the 3 fields
            unsafe {
                word_field.setNextKeyView(Some(&misspellings_field));
                misspellings_field.setNextKeyView(Some(&description_field));
                description_field.setNextKeyView(Some(&word_field));
            }

            // Pressing Return inside any field submits Add / Update
            unsafe {
                word_field.setTarget(Some(&*controller));
                word_field.setAction(Some(sel!(onApplyEntry:)));
                misspellings_field.setTarget(Some(&*controller));
                misspellings_field.setAction(Some(sel!(onApplyEntry:)));
                description_field.setTarget(Some(&*controller));
                description_field.setAction(Some(sel!(onApplyEntry:)));
            }

            let apply_w = 82.0;
            let clear_w = 72.0;
            let remove_w = 80.0;
            let btn_gap = 8.0;
            let apply_x = box_w - 12.0 - apply_w;
            let clear_x = apply_x - btn_gap - clear_w;
            let remove_x = clear_x - btn_gap - remove_w;

            let status_label = make_label(
                mtm,
                NSRect::new(
                    NSPoint::new(12.0, 11.0),
                    NSSize::new((remove_x - 20.0).max(120.0), 18.0),
                ),
                "",
                &NSFont::systemFontOfSize(11.5),
                Some(&NSColor::secondaryLabelColor()),
                NSTextAlignment::Left,
            );

            let remove_btn = make_button(
                mtm,
                NSRect::new(NSPoint::new(remove_x, 6.0), NSSize::new(remove_w, 26.0)),
                "Remove",
                &controller,
                sel!(onRemoveEntry:),
            );
            remove_btn.setEnabled(false);

            let clear_btn = make_button(
                mtm,
                NSRect::new(NSPoint::new(clear_x, 6.0), NSSize::new(clear_w, 26.0)),
                "New",
                &controller,
                sel!(onClearForm:),
            );

            let apply_btn = make_button(
                mtm,
                NSRect::new(NSPoint::new(apply_x, 6.0), NSSize::new(apply_w, 26.0)),
                "Add",
                &controller,
                sel!(onApplyEntry:),
            );

            box_content.addSubview(&word_lbl);
            box_content.addSubview(&word_field);
            box_content.addSubview(&miss_lbl);
            box_content.addSubview(&misspellings_field);
            box_content.addSubview(&desc_lbl);
            box_content.addSubview(&description_field);
            box_content.addSubview(&status_label);
            box_content.addSubview(&remove_btn);
            box_content.addSubview(&clear_btn);
            box_content.addSubview(&apply_btn);

            *controller.ivars().word_field.borrow_mut() = Some(word_field);
            *controller.ivars().misspellings_field.borrow_mut() = Some(misspellings_field);
            *controller.ivars().description_field.borrow_mut() = Some(description_field);
            *controller.ivars().status_label.borrow_mut() = Some(status_label);
            *controller.ivars().apply_btn.borrow_mut() = Some(apply_btn);
            *controller.ivars().remove_btn.borrow_mut() = Some(remove_btn);
        }
        content.addSubview(&form_box);

        // Footer hint + Cancel / Save buttons
        let footer_hint = make_label(
            mtm,
            NSRect::new(NSPoint::new(PAD, 19.0), NSSize::new(410.0, 18.0)),
            "Select a row to edit, press ↵ in a field to add/update, or press ⌘↵ to save.",
            &NSFont::systemFontOfSize(11.5),
            Some(&NSColor::secondaryLabelColor()),
            NSTextAlignment::Left,
        );
        content.addSubview(&footer_hint);

        let save_w = 88.0;
        let cancel_w = 84.0;
        let save_x = WINDOW_WIDTH - PAD - save_w;
        let cancel_x = save_x - 10.0 - cancel_w;

        let cancel_btn = make_button(
            mtm,
            NSRect::new(NSPoint::new(cancel_x, 14.0), NSSize::new(cancel_w, 28.0)),
            "Cancel",
            &controller,
            sel!(onCancel:),
        );
        cancel_btn.setKeyEquivalent(&NSString::from_str("\u{1b}"));
        content.addSubview(&cancel_btn);

        let save_btn = make_button(
            mtm,
            NSRect::new(NSPoint::new(save_x, 14.0), NSSize::new(save_w, 28.0)),
            "Save",
            &controller,
            sel!(onSave:),
        );
        save_btn.setKeyEquivalent(&NSString::from_str("\r"));
        save_btn.setKeyEquivalentModifierMask(NSEventModifierFlags::Command);
        content.addSubview(&save_btn);

        // Wire controller handles & window delegate
        *controller.ivars().window.borrow_mut() = Some(window.clone());
        *controller.ivars().table_view.borrow_mut() = Some(table_view);
        *controller.ivars().count_label.borrow_mut() = Some(count_label);

        let win_delegate: &ProtocolObject<dyn NSWindowDelegate> =
            ProtocolObject::from_ref(&*controller);
        window.setDelegate(Some(win_delegate));

        controller.reload_table_and_count();
        window.makeKeyAndOrderFront(None);
        controller.focus_word_field();

        VOCAB_EDITOR.with(|slot| {
            *slot.borrow_mut() = Some(VocabEditorHandle {
                window,
                _controller: controller,
            });
        });
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn add_update_duplicate_and_limit_transitions() {
        let mut entries = Vec::new();

        // Empty word rejected
        assert_eq!(
            apply_form_entry(&mut entries, None, "  ", "foo", "bar", 2),
            ApplyOutcome::EmptyWord
        );

        // Add first entry
        assert_eq!(
            apply_form_entry(
                &mut entries,
                None,
                "Kapitsa",
                "Capitsa, Kapitza",
                "Local MLX server",
                2
            ),
            ApplyOutcome::Added { index: 0 }
        );
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].misspellings, vec!["Capitsa", "Kapitza"]);

        // Adding case-insensitive duplicate updates existing entry in place
        assert_eq!(
            apply_form_entry(&mut entries, None, "kapitsa", "Capitsa", "Updated desc", 2),
            ApplyOutcome::Updated {
                index: 0,
                word: "kapitsa".into()
            }
        );
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].description, "Updated desc");

        // Add second entry
        assert_eq!(
            apply_form_entry(&mut entries, None, "Vibo", "Vebo", "", 2),
            ApplyOutcome::Added { index: 1 }
        );

        // Limit reached on third distinct entry
        assert_eq!(
            apply_form_entry(&mut entries, None, "Cohere", "", "", 2),
            ApplyOutcome::LimitReached
        );

        // Editing row 1 to conflict with row 0 returns DuplicateConflict
        assert_eq!(
            apply_form_entry(&mut entries, Some(1), "KAPITSA", "", "", 2),
            ApplyOutcome::DuplicateConflict {
                existing_index: 0,
                word: "kapitsa".into()
            }
        );

        // Editing row 1 cleanly updates it in place
        assert_eq!(
            apply_form_entry(
                &mut entries,
                Some(1),
                "Vibo",
                "Vebo, Veebo",
                "Dictation app",
                2
            ),
            ApplyOutcome::Updated {
                index: 1,
                word: "Vibo".into()
            }
        );
        assert_eq!(entries[1].misspellings, vec!["Vebo", "Veebo"]);
        assert_eq!(entries[1].description, "Dictation app");
    }

    #[test]
    fn commit_pending_on_save_auto_applies_non_empty_form() {
        let mut entries = vec![VocabularyEntry::word_only("Vibo")];

        // Empty word leaves list unchanged
        assert!(commit_pending_on_save(&mut entries, None, "  ", "", "", 10).is_ok());
        assert_eq!(entries.len(), 1);

        // Pending new entry gets added automatically on Save
        assert!(
            commit_pending_on_save(
                &mut entries,
                None,
                "Kapitsa",
                "Capitsa",
                "Local LLM server",
                10
            )
            .is_ok()
        );
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[1].word, "Kapitsa");

        // Pending edit on selected row gets updated automatically on Save
        assert!(
            commit_pending_on_save(&mut entries, Some(0), "Vibo", "Vebo", "macOS app", 10).is_ok()
        );
        assert_eq!(entries[0].misspellings, vec!["Vebo"]);
        assert_eq!(entries[0].description, "macOS app");
    }
}
