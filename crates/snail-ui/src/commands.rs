//! GPUI-free command catalogue shared by key bindings, menus, the palette and Settings.

use crate::words::tr;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum CommandId {
    PreviousMessage,
    NextMessage,
    ConfirmSelection,
    Compose,
    Reply,
    ReplyAll,
    SelectAllMail,
    MarkAllMailRead,
    ToggleFlagged,
    OpenMessageWindow,
    ViewSource,
    SaveEml,
    PrintMail,
    SaveMailPdf,
    ForwardAttached,
    EditAsNew,
    RedirectMessage,
    Junk,
    NotJunk,
    ManageMailboxes,
    Forward,
    Send,
    Trash,
    Archive,
    ArchiveConversation,
    ToggleRead,
    MoveToMailbox,
    CopyToMailbox,
    TagMessages,
    ToggleThreadGrouping,
    ToggleRemoteImages,
    ToggleBodyPreference,
    FocusSearch,
    OpenPalette,
    PalettePrevious,
    PaletteNext,
    PaletteConfirm,
    SaveEvent,
    Cancel,
    CycleAppearance,
    /// backlogv2 S4.2: the size of message and article text.
    TextLarger,
    TextSmaller,
    TextActualSize,
    ToggleDiagnostics,
    /// E26.3: the Compression window.
    ShowCompressionActivity,
    /// Fetch now, rather than at the next scheduled check.
    GetNewMail,
    PreviousUnread,
    NextUnread,
    ShowMail,
    ShowCalendar,
    ShowSettings,
    Quit,
    /// E21 (experimental): open the month picker; `[` / `]` step the month in scope.
    GoToMonth,
    PreviousMonth,
    NextMonth,
    /// backlog-rss: the Feeds workspace and its commands.
    ShowFeeds,
    FeedsPreviousArticle,
    FeedsNextArticle,
    FeedsNextUnread,
    FeedsPreviousUnread,
    FeedsScrollOrNextUnread,
    FeedsGoToFeed,
    FeedsToggleRead,
    FeedsToggleStar,
    FeedsOpenInBrowser,
    FeedsFullArticle,
    FeedsRefresh,
    FeedsMarkAllRead,
    FeedsMarkAboveRead,
    FeedsMarkBelowRead,
    FeedsAddFeed,
    /// backlog-calendar C3.3: quick add from anywhere, and `Q` in Calendar.
    QuickAddReminder,
    GoToReminder,
    CalendarQuickAdd,
    /// C3.9: Add to Reminders on a message.
    AddToReminders,
    /// backlog-calendar C2.1: the Calendar workspace's own keys.
    CalendarNewEvent,
    CalendarQuickAddEvent,
    CalendarToday,
    CalendarPrevious,
    CalendarNext,
    CalendarMonthView,
    CalendarWeekView,
    CalendarThreeDayView,
    CalendarDayView,
    CalendarAgendaView,
    CalendarTimelineView,
    CalendarPreviousEvent,
    CalendarNextEvent,
    CalendarGoToDate,
    CalendarSearch,
    CalendarOpenEvent,
    CalendarDeleteEvent,
    CalendarDuplicateEvent,
    CalendarCopyEvent,
    CalendarPasteEvent,
    CalendarUndo,
    CalendarShortcuts,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum CommandContext {
    Global,
    List,
    Reading,
    Compose,
    Calendar,
    Search,
    Editor,
    Feeds,
}

impl CommandContext {
    pub const fn label(self) -> &'static str {
        match self {
            Self::Global => "Global",
            Self::List => "Message list",
            Self::Reading => "Reading",
            Self::Compose => "Compose",
            Self::Calendar => "Calendar",
            Self::Search => "Search",
            Self::Editor => "Editor",
            Self::Feeds => "Feeds",
        }
    }

    pub const fn key_context(self) -> &'static str {
        match self {
            Self::Global => "Global",
            Self::List => "List",
            Self::Reading => "Reading",
            Self::Compose => "Compose",
            Self::Calendar => "Calendar",
            Self::Search => "Search",
            Self::Editor => "Editor",
            Self::Feeds => "Feeds",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum InputGuard {
    Allow,
    Block,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum EnableGuard {
    Always,
    HasMessages,
    HasSelection,
    HasReading,
    ComposeOpen,
    EventEditorOpen,
    /// Only while an experimental feature is switched on (E21: browse mail by month).
    Experimental,
    /// Only while the Feeds workspace is shown (Settings → Feeds, backlog-rss).
    FeedsEnabled,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum MenuGroup {
    Application,
    File,
    Edit,
    Message,
    Calendar,
    View,
}

impl MenuGroup {
    pub const fn title(self) -> &'static str {
        match self {
            Self::Application => "Snail",
            Self::File => "File",
            Self::Edit => "Edit",
            Self::Message => "Message",
            Self::Calendar => "Calendar",
            Self::View => "View",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct MenuPlacement {
    pub group: MenuGroup,
    pub order: u16,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Command {
    pub id: CommandId,
    pub name: &'static str,
    pub title: &'static str,
    pub default_binding: &'static str,
    pub menu: Option<MenuPlacement>,
    pub context: CommandContext,
    pub input: InputGuard,
    pub enable: EnableGuard,
}

const fn menu(group: MenuGroup, order: u16) -> Option<MenuPlacement> {
    Some(MenuPlacement { group, order })
}

macro_rules! command {
    ($id:ident, $name:literal, $title:literal, $binding:literal, $menu:expr, $context:ident, $input:ident, $enable:ident) => {
        Command {
            id: CommandId::$id,
            name: $name,
            title: $title,
            default_binding: $binding,
            menu: $menu,
            context: CommandContext::$context,
            input: InputGuard::$input,
            enable: EnableGuard::$enable,
        }
    };
}

pub const COMMANDS: &[Command] = &[
    command!(
        PreviousMessage,
        "list.up",
        "Previous message",
        "up",
        None,
        List,
        Block,
        HasMessages
    ),
    command!(
        NextMessage,
        "list.down",
        "Next message",
        "down",
        None,
        List,
        Block,
        HasMessages
    ),
    command!(
        PreviousUnread,
        "list.previous_unread",
        "Previous unread message",
        "p",
        None,
        List,
        Block,
        HasMessages
    ),
    command!(
        NextUnread,
        "list.next_unread",
        "Next unread message",
        "n",
        None,
        List,
        Block,
        HasMessages
    ),
    command!(
        GetNewMail,
        "mail.get_new",
        "Get new mail",
        "cmd-shift-n",
        menu(MenuGroup::Message, 1),
        Global,
        Allow,
        Always
    ),
    command!(
        ConfirmSelection,
        "list.confirm",
        "Confirm selection",
        "enter",
        None,
        List,
        Block,
        Always
    ),
    command!(
        Compose,
        "mail.compose",
        "New message",
        "c",
        menu(MenuGroup::File, 10),
        Global,
        Block,
        Always
    ),
    command!(
        Reply,
        "mail.reply",
        "Reply",
        "cmd-r",
        menu(MenuGroup::Message, 10),
        Reading,
        Block,
        HasReading
    ),
    command!(
        ReplyAll,
        "mail.reply_all",
        "Reply all",
        "cmd-shift-r",
        menu(MenuGroup::Message, 20),
        Reading,
        Block,
        HasReading
    ),
    command!(
        SelectAllMail,
        "list.select_all",
        "Select all messages",
        "cmd-a",
        menu(MenuGroup::Edit, 8),
        List,
        Block,
        HasMessages
    ),
    command!(
        MarkAllMailRead,
        "list.mark_all_read",
        "Mark all as read",
        "cmd-shift-u",
        menu(MenuGroup::Message, 74),
        List,
        Block,
        HasMessages
    ),
    command!(
        ToggleFlagged,
        "mail.flag",
        "Toggle flag",
        "cmd-alt-f",
        menu(MenuGroup::Message, 75),
        List,
        Block,
        HasSelection
    ),
    command!(
        OpenMessageWindow,
        "mail.open_message",
        "Open in new window",
        "cmd-o",
        menu(MenuGroup::Message, 32),
        List,
        Block,
        HasSelection
    ),
    command!(
        ViewSource,
        "mail.view_source",
        "View source",
        "cmd-u",
        menu(MenuGroup::View, 91),
        Reading,
        Block,
        HasSelection
    ),
    command!(
        SaveEml,
        "mail.save_eml",
        "Save as .eml",
        "cmd-shift-s",
        menu(MenuGroup::File, 49),
        Reading,
        Block,
        HasSelection
    ),
    command!(
        PrintMail,
        "mail.print",
        "Print message",
        "cmd-p",
        menu(MenuGroup::File, 50),
        Reading,
        Block,
        HasSelection
    ),
    command!(
        SaveMailPdf,
        "mail.save_pdf",
        "Save message as PDF",
        "",
        menu(MenuGroup::File, 51),
        Reading,
        Block,
        HasSelection
    ),
    command!(
        ForwardAttached,
        "mail.forward_attachment",
        "Forward as attachment",
        "",
        menu(MenuGroup::Message, 33),
        Reading,
        Block,
        HasSelection
    ),
    command!(
        EditAsNew,
        "mail.edit_as_new",
        "Edit as new",
        "",
        menu(MenuGroup::Message, 36),
        Reading,
        Block,
        HasSelection
    ),
    command!(
        RedirectMessage,
        "mail.redirect",
        "Redirect (SMTP)",
        "",
        menu(MenuGroup::Message, 37),
        Reading,
        Block,
        HasSelection
    ),
    command!(
        Junk,
        "mail.junk",
        "Move to Junk",
        "",
        menu(MenuGroup::Message, 76),
        List,
        Block,
        HasSelection
    ),
    command!(
        NotJunk,
        "mail.not_junk",
        "Not Junk",
        "",
        menu(MenuGroup::Message, 77),
        List,
        Block,
        HasSelection
    ),
    command!(
        ManageMailboxes,
        "mail.manage_mailboxes",
        "Manage folders and labels",
        "",
        menu(MenuGroup::Message, 78),
        List,
        Block,
        Always
    ),
    command!(
        Forward,
        "mail.forward",
        "Forward",
        "f",
        menu(MenuGroup::Message, 30),
        Reading,
        Block,
        HasReading
    ),
    command!(
        Send,
        "mail.send",
        "Send message",
        "cmd-shift-d",
        menu(MenuGroup::Message, 40),
        Compose,
        Allow,
        ComposeOpen
    ),
    command!(
        Trash,
        "mail.trash",
        "Move to Trash",
        "cmd-backspace",
        menu(MenuGroup::Message, 60),
        List,
        Block,
        HasSelection
    ),
    command!(
        Archive,
        "mail.archive",
        "Archive",
        "cmd-shift-a",
        menu(MenuGroup::Message, 50),
        List,
        Block,
        HasSelection
    ),
    command!(
        ArchiveConversation,
        "mail.archive_thread",
        "Archive conversation",
        "e",
        menu(MenuGroup::Message, 55),
        Reading,
        Block,
        HasReading
    ),
    command!(
        ToggleRead,
        "mail.toggle_read",
        "Toggle read",
        "u",
        menu(MenuGroup::Message, 70),
        List,
        Block,
        HasSelection
    ),
    command!(
        MoveToMailbox,
        "mail.move",
        "Move to mailbox",
        "m",
        menu(MenuGroup::Message, 80),
        List,
        Block,
        HasSelection
    ),
    command!(
        CopyToMailbox,
        "mail.copy",
        "Copy to mailbox",
        "shift-m",
        menu(MenuGroup::Message, 82),
        List,
        Block,
        HasSelection
    ),
    command!(
        TagMessages,
        "mail.tag",
        "Tag messages",
        "t",
        menu(MenuGroup::Message, 82),
        List,
        Block,
        HasSelection
    ),
    command!(
        ToggleThreadGrouping,
        "mail.group_threads",
        "Toggle thread grouping",
        "g",
        menu(MenuGroup::View, 40),
        List,
        Block,
        HasMessages
    ),
    command!(
        ToggleRemoteImages,
        "reader.remote_images",
        "Toggle remote images",
        "f4",
        menu(MenuGroup::View, 50),
        Reading,
        Block,
        HasReading
    ),
    command!(
        ToggleBodyPreference,
        "reader.body_preference",
        "Toggle HTML / plain text",
        "f5",
        menu(MenuGroup::View, 60),
        Reading,
        Block,
        HasReading
    ),
    command!(
        FocusSearch,
        "search.focus",
        "Search mail",
        "cmd-f",
        menu(MenuGroup::Edit, 10),
        Global,
        Allow,
        Always
    ),
    command!(
        OpenPalette,
        "palette.open",
        "Command or date search",
        "cmd-k",
        menu(MenuGroup::Edit, 20),
        Global,
        Allow,
        Always
    ),
    command!(
        PalettePrevious,
        "palette.up",
        "Previous palette result",
        "up",
        None,
        Search,
        Allow,
        Always
    ),
    command!(
        PaletteNext,
        "palette.down",
        "Next palette result",
        "down",
        None,
        Search,
        Allow,
        Always
    ),
    command!(
        PaletteConfirm,
        "palette.confirm",
        "Open palette result",
        "enter",
        None,
        Search,
        Allow,
        Always
    ),
    command!(
        SaveEvent,
        "calendar.save",
        "Save event",
        "cmd-enter",
        menu(MenuGroup::Calendar, 10),
        Editor,
        Allow,
        EventEditorOpen
    ),
    command!(
        Cancel,
        "dialog.cancel",
        "Cancel or close",
        "escape",
        None,
        Global,
        Allow,
        Always
    ),
    command!(
        CycleAppearance,
        "view.theme",
        "Cycle appearance",
        "f3",
        menu(MenuGroup::View, 70),
        Global,
        Allow,
        Always
    ),
    command!(
        TextLarger,
        "view.text_larger",
        "Larger message text",
        "cmd-=",
        menu(MenuGroup::View, 71),
        Global,
        Allow,
        Always
    ),
    command!(
        TextSmaller,
        "view.text_smaller",
        "Smaller message text",
        "cmd--",
        menu(MenuGroup::View, 72),
        Global,
        Allow,
        Always
    ),
    command!(
        TextActualSize,
        "view.text_actual_size",
        "Normal message text",
        "cmd-0",
        menu(MenuGroup::View, 73),
        Global,
        Allow,
        Always
    ),
    command!(
        ToggleDiagnostics,
        "view.diagnostics",
        "Toggle diagnostics",
        "f2",
        menu(MenuGroup::View, 80),
        Global,
        Allow,
        Always
    ),
    command!(
        ShowCompressionActivity,
        "view.compression",
        "Show Compression Activity",
        "cmd-shift-c",
        menu(MenuGroup::View, 85),
        Global,
        Allow,
        Always
    ),
    command!(
        ShowMail,
        "workspace.mail",
        "Show Mail",
        "cmd-1",
        menu(MenuGroup::View, 10),
        Global,
        Allow,
        Always
    ),
    command!(
        ShowCalendar,
        "workspace.calendar",
        "Show Calendar",
        "cmd-2",
        menu(MenuGroup::View, 20),
        Global,
        Allow,
        Always
    ),
    command!(
        ShowSettings,
        "workspace.settings",
        "Show Settings",
        "cmd-comma",
        menu(MenuGroup::Application, 10),
        Global,
        Allow,
        Always
    ),
    command!(
        Quit,
        "app.quit",
        "Quit Snail",
        "cmd-q",
        menu(MenuGroup::Application, 100),
        Global,
        Allow,
        Always
    ),
    command!(
        GoToMonth,
        "mail.go_to_month",
        "Go to month…",
        "cmd-shift-m",
        None,
        Global,
        Block,
        Experimental
    ),
    command!(
        PreviousMonth,
        "mail.previous_month",
        "Previous month",
        "[",
        None,
        Global,
        Block,
        Experimental
    ),
    command!(
        NextMonth,
        "mail.next_month",
        "Next month",
        "]",
        None,
        Global,
        Block,
        Experimental
    ),
    command!(
        QuickAddReminder,
        "reminders.quick_add",
        "Quick Add Reminder",
        "cmd-shift-t",
        menu(MenuGroup::Calendar, 20),
        Global,
        Allow,
        Always
    ),
    command!(
        GoToReminder,
        "reminders.search",
        "Go to reminder…",
        "cmd-shift-f",
        None,
        Global,
        Block,
        Always
    ),
    command!(
        CalendarQuickAdd,
        "calendar.quick_add",
        "New reminder",
        "r",
        None,
        Calendar,
        Block,
        Always
    ),
    command!(
        CalendarNewEvent,
        "calendar.new_event",
        "New event",
        "n",
        menu(MenuGroup::Calendar, 5),
        Calendar,
        Block,
        Always
    ),
    command!(
        CalendarQuickAddEvent,
        "calendar.quick_add_event",
        "Quick add event",
        "shift-n",
        menu(MenuGroup::Calendar, 6),
        Calendar,
        Block,
        Always
    ),
    command!(
        CalendarToday,
        "calendar.today",
        "Go to today",
        "t",
        menu(MenuGroup::Calendar, 30),
        Calendar,
        Block,
        Always
    ),
    command!(
        CalendarPrevious,
        "calendar.previous",
        "Previous day, week or month",
        "k",
        None,
        Calendar,
        Block,
        Always
    ),
    command!(
        CalendarNext,
        "calendar.next",
        "Next day, week or month",
        "j",
        None,
        Calendar,
        Block,
        Always
    ),
    command!(
        CalendarMonthView,
        "calendar.view_month",
        "Month view",
        "m",
        None,
        Calendar,
        Block,
        Always
    ),
    command!(
        CalendarWeekView,
        "calendar.view_week",
        "Week view",
        "w",
        None,
        Calendar,
        Block,
        Always
    ),
    command!(
        CalendarThreeDayView,
        "calendar.view_three_day",
        "3-day view",
        "3",
        None,
        Calendar,
        Block,
        Always
    ),
    command!(
        CalendarDayView,
        "calendar.view_day",
        "Day view",
        "d",
        None,
        Calendar,
        Block,
        Always
    ),
    command!(
        CalendarAgendaView,
        "calendar.view_agenda",
        "Agenda view",
        "a",
        None,
        Calendar,
        Block,
        Always
    ),
    command!(
        CalendarTimelineView,
        "calendar.view_timeline",
        "Timeline view",
        "l",
        None,
        Calendar,
        Block,
        Always
    ),
    command!(
        CalendarPreviousEvent,
        "calendar.previous_event",
        "Select previous event",
        "up",
        None,
        Calendar,
        Block,
        Always
    ),
    command!(
        CalendarNextEvent,
        "calendar.next_event",
        "Select next event",
        "down",
        None,
        Calendar,
        Block,
        Always
    ),
    command!(
        CalendarGoToDate,
        "calendar.go_to_date",
        "Go to date…",
        "g",
        menu(MenuGroup::Calendar, 31),
        Calendar,
        Block,
        Always
    ),
    command!(
        CalendarSearch,
        "calendar.search",
        "Search events…",
        "/",
        menu(MenuGroup::Calendar, 32),
        Calendar,
        Block,
        Always
    ),
    command!(
        CalendarOpenEvent,
        "calendar.open_event",
        "Open selected event",
        "enter",
        None,
        Calendar,
        Block,
        Always
    ),
    command!(
        CalendarDeleteEvent,
        "calendar.delete_event",
        "Delete selected event",
        "delete",
        None,
        Calendar,
        Block,
        Always
    ),
    command!(
        CalendarDuplicateEvent,
        "calendar.duplicate_event",
        "Duplicate event",
        "cmd-d",
        menu(MenuGroup::Calendar, 40),
        Calendar,
        Block,
        Always
    ),
    command!(
        CalendarCopyEvent,
        "calendar.copy_event",
        "Copy event",
        "cmd-c",
        None,
        Calendar,
        Block,
        Always
    ),
    command!(
        CalendarPasteEvent,
        "calendar.paste_event",
        "Paste event",
        "cmd-v",
        None,
        Calendar,
        Block,
        Always
    ),
    command!(
        CalendarUndo,
        "calendar.undo",
        "Undo in Calendar",
        "cmd-z",
        None,
        Calendar,
        Block,
        Always
    ),
    command!(
        CalendarShortcuts,
        "calendar.shortcuts",
        "Calendar keyboard shortcuts",
        "?",
        menu(MenuGroup::Calendar, 90),
        Calendar,
        Block,
        Always
    ),
    command!(
        AddToReminders,
        "message.add_to_reminders",
        "Add to Reminders",
        "shift-r",
        menu(MenuGroup::Message, 65),
        List,
        Block,
        HasSelection
    ),
    command!(
        ShowFeeds,
        "workspace.feeds",
        "Show Feeds",
        "cmd-3",
        menu(MenuGroup::View, 25),
        Global,
        Allow,
        FeedsEnabled
    ),
    command!(
        FeedsPreviousArticle,
        "feeds.previous",
        "Previous article",
        "k",
        None,
        Feeds,
        Block,
        FeedsEnabled
    ),
    command!(
        FeedsNextArticle,
        "feeds.next",
        "Next article",
        "j",
        None,
        Feeds,
        Block,
        FeedsEnabled
    ),
    command!(
        FeedsNextUnread,
        "feeds.next_unread",
        "Next unread article",
        "n",
        None,
        Feeds,
        Block,
        FeedsEnabled
    ),
    command!(
        FeedsPreviousUnread,
        "feeds.previous_unread",
        "Previous unread article",
        "p",
        None,
        Feeds,
        Block,
        FeedsEnabled
    ),
    command!(
        FeedsScrollOrNextUnread,
        "feeds.scroll_or_next_unread",
        "Scroll down, then next unread",
        "space",
        None,
        Feeds,
        Block,
        FeedsEnabled
    ),
    command!(
        FeedsGoToFeed,
        "feeds.go_to_feed",
        "Go to feed…",
        "g",
        None,
        Feeds,
        Block,
        FeedsEnabled
    ),
    command!(
        FeedsToggleRead,
        "feeds.toggle_read",
        "Mark article read or unread",
        "m",
        None,
        Feeds,
        Block,
        FeedsEnabled
    ),
    command!(
        FeedsToggleStar,
        "feeds.toggle_star",
        "Star or unstar article",
        "s",
        None,
        Feeds,
        Block,
        FeedsEnabled
    ),
    command!(
        FeedsOpenInBrowser,
        "feeds.open_in_browser",
        "Open article in browser",
        "o",
        None,
        Feeds,
        Block,
        FeedsEnabled
    ),
    command!(
        FeedsFullArticle,
        "feeds.full_article",
        "Load full article",
        "f",
        None,
        Feeds,
        Block,
        FeedsEnabled
    ),
    command!(
        FeedsRefresh,
        "feeds.refresh",
        "Refresh feeds",
        "r",
        None,
        Feeds,
        Block,
        FeedsEnabled
    ),
    command!(
        FeedsMarkAllRead,
        "feeds.mark_all_read",
        "Mark all as read",
        "shift-a",
        None,
        Feeds,
        Block,
        FeedsEnabled
    ),
    command!(
        FeedsMarkAboveRead,
        "feeds.mark_above_read",
        "Mark articles above as read",
        "shift-k",
        None,
        Feeds,
        Block,
        FeedsEnabled
    ),
    command!(
        FeedsMarkBelowRead,
        "feeds.mark_below_read",
        "Mark articles below as read",
        "shift-j",
        None,
        Feeds,
        Block,
        FeedsEnabled
    ),
    command!(
        FeedsAddFeed,
        "feeds.add",
        "Add feed…",
        "cmd-n",
        None,
        Feeds,
        Allow,
        FeedsEnabled
    ),
];

/// Further keys for a command, beside its default binding (backlog-rss R6.3: arrows and `j`/`k`
/// both move through articles, as in other feed readers).
pub const ALIASES: &[(CommandId, &str)] = &[
    // The same key with Shift, which is how it is labelled.
    (CommandId::TextLarger, "cmd-+"),
    (CommandId::FeedsPreviousArticle, "up"),
    (CommandId::FeedsNextArticle, "down"),
    (CommandId::FeedsToggleRead, "u"),
    (CommandId::FeedsOpenInBrowser, "enter"),
    // backlog-calendar C2.1: arrows and digits as well as letters.
    (CommandId::CalendarQuickAdd, "q"),
    (CommandId::CalendarPrevious, "left"),
    (CommandId::CalendarNext, "right"),
    (CommandId::CalendarMonthView, "1"),
    (CommandId::CalendarWeekView, "2"),
    (CommandId::CalendarDayView, "4"),
    (CommandId::CalendarAgendaView, "5"),
    (CommandId::CalendarTimelineView, "6"),
    (CommandId::CalendarOpenEvent, "e"),
    (CommandId::CalendarDeleteEvent, "backspace"),
];

/// A command's other keys.
pub fn aliases(id: CommandId) -> impl Iterator<Item = &'static str> {
    ALIASES
        .iter()
        .filter(move |(alias_id, _)| *alias_id == id)
        .map(|(_, binding)| *binding)
}

/// Which program's keys Snail answers to (backlogv2 S6.7).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ShortcutPreset {
    #[default]
    Snail,
    /// Thunderbird's keys where it has one for the same thing, and Snail's for the rest.
    Thunderbird,
}

/// Every key of a command that differs under Thunderbird's keys, replacing both its default and
/// its aliases. From Mozilla's published list, except the last group: Snail commands that had
/// to give up a key Thunderbird uses for something else.
const THUNDERBIRD: &[(CommandId, &[&str])] = &[
    (CommandId::Compose, &["cmd-n"]),
    (CommandId::Forward, &["cmd-l"]),
    (CommandId::EditAsNew, &["cmd-e"]),
    (CommandId::Send, &["cmd-enter"]),
    (CommandId::Archive, &["a"]),
    // A Mac's delete key is "backspace" here.
    (CommandId::Trash, &["delete", "backspace"]),
    (CommandId::Junk, &["j"]),
    (CommandId::NotJunk, &["shift-j"]),
    (CommandId::ToggleRead, &["m"]),
    (CommandId::MarkAllMailRead, &["shift-c"]),
    (CommandId::ToggleFlagged, &["s"]),
    (CommandId::NextMessage, &["down", "f"]),
    (CommandId::PreviousMessage, &["up", "b"]),
    (CommandId::GetNewMail, &["f5"]),
    (CommandId::SaveEml, &["cmd-s"]),
    // Its search box, its quick filter and its search window are all Snail's one search.
    (
        CommandId::FocusSearch,
        &["cmd-k", "cmd-shift-k", "cmd-shift-f", "cmd-f"],
    ),
    (CommandId::ShowCalendar, &["cmd-3"]),
    (CommandId::CalendarNewEvent, &["cmd-i", "n"]),
    (CommandId::CalendarToday, &["alt-end", "t"]),
    // Moved out of the way.
    (CommandId::OpenPalette, &["cmd-shift-p"]),
    (CommandId::ShowFeeds, &["cmd-2"]),
    (CommandId::MoveToMailbox, &["v"]),
    (CommandId::CopyToMailbox, &["shift-v"]),
    (CommandId::ToggleBodyPreference, &["shift-f5"]),
    (CommandId::GoToReminder, &["cmd-shift-g"]),
];

/// Every key of a command, the main one first. Empty when it has none.
pub fn bindings(command: &Command, preset: ShortcutPreset) -> Vec<&'static str> {
    if preset == ShortcutPreset::Thunderbird
        && let Some((_, keys)) = THUNDERBIRD.iter().find(|(id, _)| *id == command.id)
    {
        return keys.to_vec();
    }
    std::iter::once(command.default_binding)
        .chain(aliases(command.id))
        .filter(|binding| !binding.is_empty())
        .collect()
}

/// Every key for a command, as Settings → Keyboard and the palette show it: `j or ↓`.
pub fn bindings_label(
    command: &Command,
    preset: ShortcutPreset,
    platform: ShortcutPlatform,
) -> String {
    bindings(command, preset)
        .into_iter()
        .map(|binding| display_binding(binding, platform))
        .collect::<Vec<_>>()
        .join(tr(" or "))
}

pub fn commands() -> &'static [Command] {
    COMMANDS
}

pub fn command(id: CommandId) -> &'static Command {
    COMMANDS
        .iter()
        .find(|command| command.id == id)
        .expect("every CommandId belongs to the catalogue")
}

pub fn context_predicate(command: &Command) -> String {
    let base = command.context.key_context();
    match command.input {
        InputGuard::Allow => base.to_string(),
        InputGuard::Block => format!("{base} && !Input"),
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ShortcutPlatform {
    Mac,
    Other,
}

pub fn display_binding(binding: &str, platform: ShortcutPlatform) -> String {
    // Key by key, so "backspace" is not read as "back" + "space".
    let keys: Vec<&str> = if let Some(modifiers) = binding.strip_suffix("--") {
        // The last key is the minus itself.
        modifiers.split('-').chain(["-"]).collect()
    } else if binding.len() > 1 {
        binding.split('-').collect()
    } else {
        vec![binding]
    };
    // A letter pressed with a modifier is written as on the keycap: Ctrl+K, but plain k.
    let chord = keys.len() > 1;
    let shown: Vec<String> = keys
        .into_iter()
        .map(|key| match (platform, key) {
            (ShortcutPlatform::Mac, "cmd") => "⌘",
            (ShortcutPlatform::Mac, "shift") => "⇧",
            (ShortcutPlatform::Mac, "alt") => "⌥",
            (ShortcutPlatform::Mac, "backspace") => "⌫",
            (ShortcutPlatform::Mac, "enter") => "↵",
            (ShortcutPlatform::Mac, "escape") => "Esc",
            (ShortcutPlatform::Other, "cmd") => tr("Ctrl"),
            (ShortcutPlatform::Other, "shift") => tr("Shift"),
            (ShortcutPlatform::Other, "alt") => tr("Alt"),
            (ShortcutPlatform::Other, "backspace") => tr("Backspace"),
            (ShortcutPlatform::Other, "delete") => tr("Delete"),
            (ShortcutPlatform::Other, "enter") => tr("Enter"),
            (ShortcutPlatform::Other, "escape") => tr("Esc"),
            (_, "comma") => ",",
            (_, "end") => tr("End"),
            (_, "space") => tr("Space"),
            (_, "up") => "↑",
            (_, "down") => "↓",
            (_, "left") => "←",
            (_, "right") => "→",
            (_, key) => key,
        })
        .map(|key| {
            let function_key = key.len() > 1 && key.starts_with('f');
            if (chord && key.len() == 1) || function_key {
                key.to_ascii_uppercase()
            } else {
                key.to_string()
            }
        })
        .collect();
    match platform {
        ShortcutPlatform::Mac => shown.concat(),
        ShortcutPlatform::Other => shown.join("+"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    #[test]
    fn catalogue_metadata_is_complete_and_unique() {
        let mut ids = HashSet::new();
        let mut names = HashSet::new();
        for command in commands() {
            assert!(ids.insert(command.id), "duplicate command id");
            assert!(
                names.insert(command.name),
                "duplicate command name {}",
                command.name
            );
            assert!(!command.title.is_empty());
            assert!(!command.default_binding.is_empty() || command.menu.is_some());
            assert!(!context_predicate(command).is_empty());
        }
    }

    #[test]
    fn handoff_shortcuts_are_exact() {
        let binding = |id| command(id).default_binding;
        assert_eq!(binding(CommandId::PreviousMessage), "up");
        assert_eq!(binding(CommandId::NextMessage), "down");
        assert_eq!(binding(CommandId::Reply), "cmd-r");
        assert_eq!(binding(CommandId::Send), "cmd-shift-d");
        assert_eq!(binding(CommandId::Trash), "cmd-backspace");
        assert_eq!(binding(CommandId::Archive), "cmd-shift-a");
        assert_eq!(binding(CommandId::FocusSearch), "cmd-f");
        assert_eq!(binding(CommandId::OpenPalette), "cmd-k");
        assert_eq!(binding(CommandId::SaveEvent), "cmd-enter");
        assert_eq!(binding(CommandId::Cancel), "escape");
    }

    /// Commands offered on the same screen must not share a key, whichever keys are chosen.
    #[test]
    fn no_preset_gives_one_key_to_two_commands() {
        use CommandContext::{Calendar, Compose, Editor, Feeds, Global, List, Reading};
        for preset in [ShortcutPreset::Snail, ShortcutPreset::Thunderbird] {
            for screen in [
                &[Global, List, Reading][..],
                &[Global, Compose],
                &[Global, Calendar],
                &[Global, Editor],
                &[Global, Feeds],
            ] {
                let mut taken = std::collections::HashMap::new();
                for command in commands().iter().filter(|it| screen.contains(&it.context)) {
                    for key in bindings(command, preset) {
                        // In Feeds, "new" means a feed.
                        if command.id == CommandId::Compose && screen.contains(&Feeds) {
                            continue;
                        }
                        if let Some(other) = taken.insert(key, command.id) {
                            panic!("{preset:?}: {key} is {other:?} and {:?}", command.id);
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn a_plain_thunderbird_key_never_fires_while_typing() {
        for (id, keys) in THUNDERBIRD {
            for key in *keys {
                if key.trim_start_matches("shift-").len() == 1 || key.contains("delete") {
                    assert!(
                        context_predicate(command(*id)).ends_with("&& !Input"),
                        "{id:?} on {key}"
                    );
                }
            }
        }
    }

    #[test]
    fn printable_shortcuts_are_blocked_inside_inputs() {
        for id in [
            CommandId::Compose,
            CommandId::Forward,
            CommandId::ArchiveConversation,
            CommandId::ToggleRead,
            CommandId::MoveToMailbox,
            CommandId::ToggleThreadGrouping,
        ] {
            assert!(context_predicate(command(id)).ends_with("&& !Input"));
        }
        assert_eq!(context_predicate(command(CommandId::OpenPalette)), "Global");
    }

    #[test]
    fn feeds_keys_follow_feed_reader_conventions() {
        let binding = |id| command(id).default_binding;
        assert_eq!(binding(CommandId::FeedsNextArticle), "j");
        assert_eq!(binding(CommandId::FeedsPreviousArticle), "k");
        assert_eq!(binding(CommandId::FeedsNextUnread), "n");
        assert_eq!(binding(CommandId::FeedsPreviousUnread), "p");
        assert_eq!(binding(CommandId::FeedsToggleRead), "m");
        assert_eq!(binding(CommandId::FeedsFullArticle), "f");
        assert_eq!(
            bindings_label(
                command(CommandId::FeedsNextArticle),
                ShortcutPreset::Snail,
                ShortcutPlatform::Mac
            ),
            "j or ↓"
        );
        // A key with Cmd or Ctrl types nothing, so only the plain ones stay out of inputs.
        for (id, _) in ALIASES.iter().filter(|(_, key)| !key.contains("cmd-")) {
            assert!(context_predicate(command(*id)).ends_with("&& !Input"));
        }
    }

    #[test]
    fn calendar_keys_are_single_letters_outside_inputs() {
        let binding = |id| command(id).default_binding;
        assert_eq!(binding(CommandId::CalendarNewEvent), "n");
        assert_eq!(binding(CommandId::CalendarQuickAdd), "r");
        assert_eq!(binding(CommandId::CalendarToday), "t");
        assert_eq!(binding(CommandId::CalendarGoToDate), "g");
        assert_eq!(binding(CommandId::CalendarSearch), "/");
        assert_eq!(binding(CommandId::CalendarShortcuts), "?");
        assert_eq!(
            bindings_label(
                command(CommandId::CalendarNext),
                ShortcutPreset::Snail,
                ShortcutPlatform::Other
            ),
            "j or →"
        );
        assert_eq!(
            bindings_label(
                command(CommandId::CalendarMonthView),
                ShortcutPreset::Snail,
                ShortcutPlatform::Other
            ),
            "m or 1"
        );
        assert_eq!(
            bindings_label(
                command(CommandId::CalendarTimelineView),
                ShortcutPreset::Snail,
                ShortcutPlatform::Other
            ),
            "l or 6"
        );
        for command in commands()
            .iter()
            .filter(|command| command.context == CommandContext::Calendar)
        {
            assert!(context_predicate(command).ends_with("&& !Input"));
        }
        // No key means two things in Calendar.
        let mut seen = HashSet::new();
        for command in commands()
            .iter()
            .filter(|command| command.context == CommandContext::Calendar)
        {
            for key in std::iter::once(command.default_binding).chain(aliases(command.id)) {
                assert!(seen.insert(key), "{key} is bound twice in Calendar");
            }
        }
    }

    #[test]
    fn bindings_render_with_platform_glyphs() {
        assert_eq!(display_binding("cmd-shift-a", ShortcutPlatform::Mac), "⌘⇧A");
        assert_eq!(
            display_binding("cmd-backspace", ShortcutPlatform::Mac),
            "⌘⌫"
        );
        assert_eq!(
            display_binding("cmd-enter", ShortcutPlatform::Other),
            "Ctrl+Enter"
        );
        assert_eq!(
            display_binding("backspace", ShortcutPlatform::Other),
            "Backspace"
        );
        assert_eq!(
            display_binding("cmd-comma", ShortcutPlatform::Other),
            "Ctrl+,"
        );
        assert_eq!(display_binding("?", ShortcutPlatform::Mac), "?");
        assert_eq!(display_binding("k", ShortcutPlatform::Other), "k");
        assert_eq!(
            display_binding("shift-f5", ShortcutPlatform::Other),
            "Shift+F5"
        );
    }
}
