use std::{
   cell::{
      Cell,
      RefCell,
   },
   collections::{
      HashMap,
      HashSet,
   },
};

use exports::sunbird::plugin::ui_handler::Event;
use sunbird::plugin::{
   commands::{
      Choice as OptionChoice,
      ChoiceValue,
      Command,
      CommandOption,
      CommandShape,
      Invocation,
      OptionKind,
      OptionValue,
      Outcome,
      declare_command,
   },
   discord::get,
   discord_write::{
      Write,
      WriteMethod,
      send,
   },
   host::{
      current_user,
      defer,
      now,
      sleep,
   },
   http::{
      Method as HttpMethod,
      Request as HttpRequest,
      fetch_with_redirects,
   },
   json::Value,
   log::{
      Level,
      write,
   },
   settings::{
      self,
      Kind,
      Spec,
      SwitchSpec,
   },
   types::Place,
   ui::{
      Align,
      Button,
      ButtonStyle,
      Component,
      Mounted,
      Node,
      Progress,
      Scroll,
      Space,
      Stack,
      Text,
      TextStyle,
      UiError,
      open_page,
      toast,
   },
};

use crate::model::{
   Quest,
   QuestView,
   Reward,
   Status,
   Task,
   action_label,
   clean_label,
   deadline_text,
   empty_message,
   parse_timestamp_ms,
   progress_fraction,
   select_quests,
   summary_line,
   task_progress,
};

const QUEST_PATH: &str = "/quests/@me";
const PAGE_TITLE: &str = "Discord Quests";
/// How often the quests are asked for before the board gives up on an answer
/// for the account in front.
const FETCH_TRIES: usize = 3;
const VIEWS: [QuestView; 4] = [
   QuestView::Active,
   QuestView::Ready,
   QuestView::Orbs,
   QuestView::All,
];

#[derive(Clone, Copy, Debug, PartialEq, Eq, sunbird_sdk::Tag)]
enum Hook {
   Root,
   FilterActive,
   FilterReady,
   FilterOrbs,
   FilterAll,
   Refresh,
   QuestsCommand,
   /// The background loop of the auto settings.
   Auto,
}

struct Board {
   _mounted:    Mounted,
   scroll:      Node,
   list:        Node,
   summary:     Node,
   filters:     [(QuestView, Node); 4],
   view:        QuestView,
   /// The account the quests belong to.
   account:     Option<u64>,
   quests:      Vec<Quest>,
   generation:  u64,
   /// Counts Refresh presses, so only the newest one writes its result.
   refresh_seq: u64,
   /// Fixed for the board's whole life, so its countdown loop stops when
   /// another board replaces it.
   lifetime:    u64,
}

thread_local! {
   static COMMAND: RefCell<Option<Command>> = const { RefCell::new(None) };
   static BOARD: RefCell<Option<Board>> = const { RefCell::new(None) };
   static AUTO: RefCell<AutoState> = RefCell::new(AutoState::default());
   /// The request to open the board that is still waiting for its quests.
   static OPENING: Cell<Option<u64>> = const { Cell::new(None) };
   static LAST_ID: Cell<u64> = const { Cell::new(0) };
   /// How many account switches the plugin was told of.
   static SWITCHES: Cell<u64> = const { Cell::new(0) };
}

/// A number no board or request to open one had before.
fn fresh_id() -> u64 {
   let id = LAST_ID.get().wrapping_add(1);
   LAST_ID.set(id);
   id
}

#[derive(Debug)]
enum FetchError {
   Request,
   Http(u16),
   Data,
   /// Every answer was for another account than the one in front.
   Account,
}

impl FetchError {
   fn user_message(&self) -> String {
      match self {
         Self::Request => {
            "Couldn't reach Discord's quest service. Check your connection and try again."
               .to_owned()
         },
         Self::Http(429) => {
            "Discord is rate limiting quest requests. Try again in a little while.".to_owned()
         },
         Self::Http(401 | 403) => {
            "Discord did not allow this session to read your quests. Try again once the client has \
             finished loading."
               .to_owned()
         },
         Self::Http(status) if (500..600).contains(status) => {
            format!("Discord's quest service is having trouble (HTTP {status}). Try again later.")
         },
         Self::Http(status) => {
            format!("Discord refused the quest request (HTTP {status}). Try again later.")
         },
         Self::Data => {
            "Discord returned quest data in a format this plugin doesn't understand.".to_owned()
         },
         Self::Account => {
            "Discord answered for another account. Try again in a little while.".to_owned()
         },
      }
   }
}

fn field(value: &Value, path: &[&str]) -> Option<Value> {
   let (first, rest) = path.split_first()?;
   let next = value.get(first)?;
   if rest.is_empty() {
      Some(next)
   } else {
      field(&next, rest)
   }
}

fn first_text(value: &Value, paths: &[&[&str]]) -> Option<String> {
   paths.iter().find_map(|path| {
      field(value, path)
         .and_then(|found| found.text())
         .filter(|text| !text.trim().is_empty())
   })
}

fn first_value(value: &Value, paths: &[&[&str]]) -> Option<Value> {
   paths.iter().find_map(|path| field(value, path))
}

fn first_number(value: &Value, paths: &[&[&str]]) -> Option<f64> {
   paths
      .iter()
      .find_map(|path| field(value, path).and_then(|found| found.number()))
      .filter(|number| number.is_finite())
}

fn non_empty_number(value: Option<f64>) -> Option<f64> {
   value.filter(|number| number.is_finite() && *number > 0.0)
}

async fn fetch_quest_entries() -> Result<Vec<Value>, FetchError> {
   let response = get(QUEST_PATH.to_owned())
      .await
      .map_err(|_| FetchError::Request)?;
   if !(200..300).contains(&response.status) {
      return Err(FetchError::Http(response.status));
   }
   let json = Value::parse(&response.body).ok_or(FetchError::Data)?;
   let quests = json.get("quests").ok_or(FetchError::Data)?;
   if quests.kind() != sunbird::plugin::json::Kind::Array {
      return Err(FetchError::Data);
   }
   Ok(quests.items())
}

/// The quests Discord lists, and the account they belong to when one of them
/// was accepted, since only an accepted quest names its user.
async fn fetch_quests() -> Result<(Vec<Quest>, Option<u64>), FetchError> {
   let entries = fetch_quest_entries().await?;
   let owner = entries.iter().find_map(|entry| {
      first_value(entry, &[&["user_status", "user_id"], &[
         "userStatus",
         "userId",
      ]])?
      .unsigned()
   });
   let quests = entries
      .iter()
      .enumerate()
      .map(|(index, entry)| parse_quest(entry, index))
      .collect();
   Ok((quests, owner))
}

/// The quests of the account in front, and that account. It asks again when
/// the answer is another account's, or when another account came to the front
/// before it, even if the first one is back by then.
async fn fetch_front_quests() -> (Option<u64>, Result<Vec<Quest>, FetchError>) {
   for _ in 0..FETCH_TRIES {
      let account = current_user();
      let switches = SWITCHES.get();
      let answer = fetch_quests().await;
      let switched = current_user() != account || SWITCHES.get() != switches;
      let owner = answer.as_ref().ok().and_then(|(_, owner)| *owner);
      let foreign = owner.is_some() && account.is_some() && owner != account;
      if !switched && !foreign {
         return (account, answer.map(|(quests, _)| quests));
      }
   }
   (current_user(), Err(FetchError::Account))
}

fn parse_quest(entry: &Value, index: usize) -> Quest {
   let id = first_text(entry, &[&["id"]]).unwrap_or_else(|| format!("unknown-{index}"));
   let raw_name = first_text(entry, &[
      &["config", "messages", "quest_name"],
      &["config", "messages", "questName"],
      &["config", "messages", "game_title"],
      &["config", "messages", "gameTitle"],
      &["config", "messages", "name"],
   ]);
   let name = clean_label(
      raw_name.as_deref().unwrap_or("Untitled quest"),
      "Untitled quest",
   );
   let config = entry.get("config");
   let (rewards, orb_total) = config
      .as_ref()
      .map(parse_rewards)
      .unwrap_or_else(|| (Vec::new(), 0));

   let status = first_value(entry, &[&["user_status"], &["userStatus"]]);
   let (tasks, all_required) = config
      .as_ref()
      .map(|config| parse_tasks(config, status.as_ref()))
      .unwrap_or_default();
   let expires_at_ms = config
      .as_ref()
      .and_then(|config| first_text(config, &[&["expires_at"], &["expiresAt"]]))
      .and_then(|raw| parse_timestamp_ms(&raw));
   let rewards_expire_at_ms = config
      .as_ref()
      .and_then(|config| {
         first_text(config, &[&["rewards_config", "rewards_expire_at"], &[
            "rewardsConfig",
            "rewardsExpireAt",
         ]])
      })
      .and_then(|raw| parse_timestamp_ms(&raw));
   let status_flag = |paths: &[&[&str]]| {
      status
         .as_ref()
         .and_then(|status| first_text(status, paths))
         .is_some()
   };
   let enrolled = status_flag(&[&["enrolled_at"], &["enrolledAt"]])
      || status
         .as_ref()
         .and_then(|status| status.get("progress"))
         .is_some_and(|progress| !progress.entries().is_empty());
   let completed = status_flag(&[&["completed_at"], &["completedAt"]]);
   let claimed = status_flag(&[&["claimed_at"], &["claimedAt"]]);

   Quest {
      id,
      name,
      rewards,
      orb_total,
      tasks,
      expires_at_ms,
      rewards_expire_at_ms,
      all_required,
      enrolled,
      completed,
      claimed,
   }
}

fn parse_rewards(config: &Value) -> (Vec<Reward>, u64) {
   let entries = first_value(config, &[
      &["rewards_config", "rewards"],
      &["rewardsConfig", "rewards"],
      &["rewards", "rewards"],
   ])
   .map(|rewards| rewards.items())
   .unwrap_or_default();
   let mut parsed = Vec::new();
   let mut total = 0_u64;
   for reward in entries {
      let orbs = non_empty_number(first_number(&reward, &[&["orb_quantity"], &[
         "orbQuantity",
      ]]))
      .map_or(0, |amount| amount.round() as u64);
      let raw_name = first_text(&reward, &[&["messages", "name"], &["name"], &[
         "messages", "title",
      ]]);
      let has_name = raw_name.is_some();
      let name = match raw_name {
         Some(raw) => clean_label(&raw, "Reward"),
         None if orbs > 0 => format!("{orbs} Orbs"),
         None => "Reward".to_owned(),
      };
      if has_name || orbs > 0 {
         total = total.saturating_add(orbs);
         parsed.push(Reward { name, orbs });
      }
   }
   (parsed, total)
}

/// The quest's tasks, and whether all of them are needed rather than any one.
fn parse_tasks(config: &Value, status: Option<&Value>) -> (Vec<Task>, bool) {
   let mut entries = Vec::new();
   let mut all_required = false;
   for key in [
      "task_config_v2",
      "taskConfigV2",
      "task_config",
      "taskConfig",
   ] {
      if let Some(tasks) = field(config, &[key, "tasks"]) {
         let found = tasks.entries();
         if !found.is_empty() {
            entries = found;
            all_required = first_text(config, &[&[key, "join_operator"], &[key, "joinOperator"]])
               .is_some_and(|join| join.eq_ignore_ascii_case("and"));
            break;
         }
      }
   }
   let stream_progress = status.and_then(|status| {
      non_empty_number(first_number(status, &[&["stream_progress_seconds"], &[
         "streamProgressSeconds",
      ]]))
   });
   let progress = status.and_then(|status| status.get("progress"));
   let tasks = entries
      .into_iter()
      .map(|(key, task)| {
         let target = first_number(&task, &[&["target"]]).unwrap_or(0.0);
         let current = progress
            .as_ref()
            .and_then(|progress| progress.get(&key))
            .and_then(|value| value.get("value"))
            .and_then(|value| value.number())
            .filter(|value| value.is_finite())
            .or(stream_progress)
            .unwrap_or(0.0)
            .max(0.0);
         Task {
            key,
            target,
            current,
         }
      })
      .collect();
   (tasks, all_required)
}

const fn stack(gap: Space, align: Align, wrap: bool) -> Stack {
   Stack { gap, align, wrap }
}

fn text_component(value: &str, style: TextStyle) -> Component {
   Component::Text(Text {
      value: value.to_owned(),
      style,
      color: None,
   })
}

fn text_node(value: &str, style: TextStyle) -> Result<Node, String> {
   Node::create(0, &text_component(value, style)).map_err(ui_error)
}

fn ui_error(error: UiError) -> String {
   error.name().to_owned()
}

fn filter_button(view: QuestView, active: bool) -> Component {
   Component::Button(Button {
      label: view.label().to_owned(),
      icon: None,
      style: ButtonStyle::Secondary,
      active,
      disabled: false,
   })
}

const fn view_tag(view: QuestView) -> Hook {
   match view {
      QuestView::Active => Hook::FilterActive,
      QuestView::Ready => Hook::FilterReady,
      QuestView::Orbs => Hook::FilterOrbs,
      QuestView::All => Hook::FilterAll,
   }
}

fn build_quest_list(quests: &[Quest], view: QuestView, now_ms: u64) -> Result<Node, String> {
   let list = Node::create(
      0,
      &Component::Column(stack(Space::Md, Align::Stretch, false)),
   )
   .map_err(ui_error)?;
   let visible = select_quests(quests, view, now_ms);
   if visible.is_empty() {
      list.insert(&text_node(empty_message(view), TextStyle::Muted)?, None);
      return Ok(list);
   }
   for quest in visible {
      let card = Node::create(
         0,
         &Component::Column(stack(Space::Xs, Align::Stretch, false)),
      )
      .map_err(ui_error)?;
      card.insert(&text_node(&quest.name, TextStyle::Heading)?, None);

      let status = quest.status(now_ms);
      let primary = quest.primary_task();
      let action = primary.map_or_else(
         || "Task details not listed".to_owned(),
         |task| action_label(&task.key),
      );
      let body = match primary {
         Some(task) if !quest.completed && task.target > 0.0 => {
            format!("{action} · {}", task_progress(task, false))
         },
         Some(_) if quest.completed => format!("{action} · Done"),
         Some(_) => format!("{action} · Progress unavailable"),
         None => action.to_owned(),
      };
      card.insert(&text_node(&body, TextStyle::Body)?, None);
      if let Some(task) = primary
         && !quest.completed
         && task.target > 0.0
         && let Ok(bar) = Node::create_progress(0, &Progress {
            value: progress_fraction(task),
            label: format!("{} progress", quest.name),
         })
      {
         card.insert(&bar, None);
      }

      let mut meta = vec![status.label().to_owned(), quest.reward_text()];
      if status != Status::Claimed {
         meta.push(deadline_text(quest.deadline_ms(), now_ms));
      }
      if quest.all_required {
         let needed = quest
            .remaining_required()
            .iter()
            .map(|task| format!("{} {}", action_label(&task.key), task_progress(task, false)))
            .collect::<Vec<_>>();
         if !quest.completed && !needed.is_empty() {
            meta.push(format!("Also needed: {}", needed.join(", ")));
         }
      } else {
         let other = quest.other_task_labels();
         if !other.is_empty() {
            meta.push(format!("Other options: {}", other.join(", ")));
         }
      }
      card.insert(&text_node(&meta.join(" · "), TextStyle::Muted)?, None);
      list.insert(&card, None);
   }
   Ok(list)
}

fn rerender(board: &mut Board) -> Result<(), String> {
   let now_ms = now();
   let new_list = build_quest_list(&board.quests, board.view, now_ms)?;
   let _ = board.summary.update(&text_component(
      &summary_line(&board.quests, now_ms),
      TextStyle::Muted,
   ));
   for (view, node) in &board.filters {
      let _ = node.update(&filter_button(*view, *view == board.view));
   }
   board.scroll.remove(&board.list);
   board.scroll.insert(&new_list, None);
   board.list = new_list;
   Ok(())
}

fn open_board(account: Option<u64>, quests: Vec<Quest>, view: QuestView) -> Result<(), String> {
   let now_ms = now();
   let root = Node::create(
      Hook::Root.into(),
      &Component::Column(stack(Space::Md, Align::Stretch, false)),
   )
   .map_err(ui_error)?;
   root.insert(&text_node("Your quests", TextStyle::Heading)?, None);

   let filter_row =
      Node::create(0, &Component::Row(stack(Space::Sm, Align::Center, true))).map_err(ui_error)?;
   let mut filters = Vec::with_capacity(VIEWS.len());
   for candidate in VIEWS {
      let node = Node::create(
         view_tag(candidate).into(),
         &filter_button(candidate, candidate == view),
      )
      .map_err(ui_error)?;
      filter_row.insert(&node, None);
      filters.push((candidate, node));
   }
   filter_row.insert(
      &Node::create(
         Hook::Refresh.into(),
         &Component::Button(Button {
            label:    "Refresh".to_owned(),
            icon:     None,
            style:    ButtonStyle::Secondary,
            active:   false,
            disabled: false,
         }),
      )
      .map_err(ui_error)?,
      None,
   );
   root.insert(&filter_row, None);

   let summary = Node::create(
      0,
      &text_component(&summary_line(&quests, now_ms), TextStyle::Muted),
   )
   .map_err(ui_error)?;
   root.insert(&summary, None);

   let scroll = Node::create(
      0,
      &Component::Scroll(Scroll {
         max_height: None,
         columns:    1,
      }),
   )
   .map_err(ui_error)?;
   let list = build_quest_list(&quests, view, now_ms)?;
   scroll.insert(&list, None);
   root.insert(&scroll, None);
   root.insert(
      &text_node(
         "Read-only unless an auto setting is on. Progress comes from your normal Discord activity, or from the auto settings on the plugin's settings page.",
         TextStyle::Muted,
      )?,
      None,
   );
   let mounted = open_page(PAGE_TITLE, &root).map_err(ui_error)?;
   let filters = filters
      .try_into()
      .map_err(|_| "Could not build the quest filters".to_owned())?;
   let generation = BOARD.with_borrow(|slot| {
      slot
         .as_ref()
         .map_or(0, |board| board.generation.wrapping_add(1))
   });
   let lifetime = fresh_id();
   BOARD.set(Some(Board {
      _mounted: mounted,
      scroll,
      list,
      summary,
      filters,
      view,
      account,
      quests,
      generation,
      refresh_seq: 0,
      lifetime,
   }));
   defer(Hook::Root.into(), lifetime);
   Ok(())
}

fn show_board(account: Option<u64>, quests: Vec<Quest>, view: QuestView) -> Result<(), String> {
   let same_account =
      BOARD.with_borrow(|slot| slot.as_ref().is_some_and(|board| board.account == account));
   if same_account {
      BOARD.with_borrow_mut(|slot| {
         let Some(board) = slot.as_mut() else {
            return Ok(());
         };
         board.generation = board.generation.wrapping_add(1);
         board.quests = quests;
         board.view = view;
         rerender(board)
      })
   } else {
      // A board with another account's quests goes before its successor is
      // built, so they can't stay on screen when that fails.
      drop(BOARD.take());
      open_board(account, quests, view)
   }
}

fn change_view(view: QuestView) {
   let result = BOARD.with_borrow_mut(|slot| {
      let Some(board) = slot.as_mut() else {
         return Ok(());
      };
      board.view = view;
      rerender(board)
   });
   if let Err(error) = result {
      write(
         Level::Warn,
         &format!("could not redraw the quest board: {error}"),
      );
      toast("Could not redraw the quest board");
   }
}

async fn refresh_board() {
   // A second Refresh can finish before the first: only the newest one, on
   // the same board, may write. The counters start over with each board, so
   // the lifetime tells a reopened board from the one that asked.
   let started = BOARD.with_borrow_mut(|slot| {
      slot.as_mut().map(|board| {
         board.refresh_seq = board.refresh_seq.wrapping_add(1);
         (board.lifetime, board.generation, board.refresh_seq)
      })
   });
   let (account, quests) = fetch_front_quests().await;
   let now = BOARD.with_borrow(|slot| {
      slot
         .as_ref()
         .map(|board| (board.lifetime, board.generation, board.refresh_seq))
   });
   if now != started {
      return;
   }
   match quests {
      Ok(quests) => {
         let Some(view) = BOARD.with_borrow(|slot| slot.as_ref().map(|board| board.view)) else {
            return;
         };
         let result = show_board(account, quests, view);
         if let Err(error) = result {
            write(
               Level::Warn,
               &format!("could not redraw the quest board: {error}"),
            );
            toast("Could not redraw the quest board");
         }
      },
      Err(error) => {
         write(Level::Warn, &format!("quest refresh failed: {error:?}"));
         toast(&error.user_message());
      },
   }
}

fn command_shape() -> CommandShape {
   let choices = VIEWS
      .iter()
      .map(|view| {
         OptionChoice {
            name:  view.label().to_owned(),
            value: ChoiceValue::Text(view.label().to_ascii_lowercase()),
         }
      })
      .collect();
   CommandShape::Options(vec![CommandOption {
      name: "view".to_owned(),
      description: "Which quests to show (default: Active)".to_owned(),
      kind: OptionKind::Text,
      required: false,
      choices,
      min_length: Some(3),
      max_length: Some(6),
      ..Default::default()
   }])
}

fn chosen_view(invocation: &Invocation) -> QuestView {
   invocation
      .arguments
      .iter()
      .find_map(|argument| {
         match &argument.value {
            OptionValue::Text(value) if argument.name == "view" => QuestView::from_arg(value),
            _ => None,
         }
      })
      .unwrap_or(QuestView::Active)
}

async fn open_from_entry(view: QuestView) -> Outcome {
   let request = fresh_id();
   OPENING.set(Some(request));
   let (account, quests) = fetch_front_quests().await;
   if OPENING.get() != Some(request) {
      // The board was asked for again meanwhile, and that request shows it.
      return Outcome::None;
   }
   OPENING.set(None);
   match quests {
      Ok(quests) => {
         let count = quests.len();
         match show_board(account, quests, view) {
            Ok(()) => {
               write(
                  Level::Info,
                  &format!("opened quest board with {count} quests"),
               );
               Outcome::None
            },
            Err(error) => {
               write(
                  Level::Warn,
                  &format!("could not open the quest board: {error}"),
               );
               Outcome::Reply(format!("Discord Quests couldn't open the board ({error})."))
            },
         }
      },
      Err(error) => {
         write(Level::Warn, &format!("quest request failed: {error:?}"));
         Outcome::Reply(format!("Discord Quests: {}", error.user_message()))
      },
   }
}

const AUTO_ACCEPT_KEY: &str = "auto_accept";
const AUTO_COMPLETE_KEY: &str = "auto_complete";
const AUTO_CLAIM_KEY: &str = "auto_claim";
const ORB_ONLY_KEY: &str = "orb_only";
const VIDEO_GAP_MS: u64 = 9_000;
const HEARTBEAT_GAP_MS: u64 = 55_000;
const IDLE_POLL_MS: u64 = 60_000;

/// What the background loop remembers between runs: when a task was last sent,
/// which rewards were already tried, and which messages it has already logged.
#[derive(Default)]
struct AutoState {
   last_video:        HashMap<String, u64>,
   last_beat:         HashMap<String, u64>,
   claim_tried:       HashSet<String>,
   achievement_tried: HashSet<String>,
   stream_blocked:    HashSet<String>,
   stream_key:        Option<String>,
   logged:            HashSet<String>,
   was_on:            Option<bool>,
}

fn json_string(value: &str) -> String {
   let mut out = String::with_capacity(value.len() + 2);
   out.push('"');
   for ch in value.chars() {
      match ch {
         '"' => out.push_str("\\\""),
         '\\' => out.push_str("\\\\"),
         '\n' => out.push_str("\\n"),
         '\r' => out.push_str("\\r"),
         '\t' => out.push_str("\\t"),
         c if u32::from(c) < 0x20 => {
            out.push_str(&format!("\\u{:04x}", u32::from(c)));
         }
         c => out.push(c),
      }
   }
   out.push('"');
   out
}

fn json_opt(value: Option<&str>) -> String {
   value.map_or_else(|| "null".to_owned(), json_string)
}

fn enroll_body(sealed: Option<&str>) -> String {
   format!(
      "{{\"location\":11,\"is_targeted\":false,\"metadata_sealed\":null,\"traffic_metadata_sealed\":{}}}",
      json_opt(sealed)
   )
}

fn claim_body(sealed: Option<&str>) -> String {
   format!(
      "{{\"platform\":0,\"location\":11,\"is_targeted\":false,\"metadata_sealed\":null,\"traffic_metadata_sealed\":{}}}",
      json_opt(sealed)
   )
}

fn video_body(timestamp: f64) -> String {
   format!("{{\"timestamp\":{timestamp:.6}}}")
}

fn heartbeat_body(application_id: &str) -> String {
   format!(
      "{{\"application_id\":{},\"terminal\":false}}",
      json_string(application_id)
   )
}

fn stream_heartbeat_body(application_id: &str, stream_key: &str) -> String {
   format!(
      "{{\"stream_key\":{},\"application_id\":{},\"terminal\":false}}",
      json_string(stream_key),
      json_string(application_id)
   )
}

enum AutoTask {
   Video {
      key:     String,
      target:  f64,
      current: f64,
   },
   Play {
      app_id:  String,
      target:  f64,
      current: f64,
   },
   Stream {
      app_id:  String,
      target:  f64,
      current: f64,
   },
   Achievement {
      app_id: String,
      target: f64,
   },
   Unsupported {
      keys: String,
   },
}

fn switch_on(key: &str, default: bool) -> bool {
   match settings::get(key) {
      settings::Value::Switch(value) => value,
      _ => default,
   }
}

async fn post_json(path: String, body: String) -> Result<(u16, Option<Value>), String> {
   let response = send(Write {
      method: WriteMethod::Post,
      path,
      body: Some(body),
   })
   .await
   .map_err(|error| format!("{error:?}"))?;
   Ok((response.status, Value::parse(&response.body)))
}

fn error_text(parsed: Option<&Value>) -> Option<String> {
   parsed.and_then(|root| first_text(root, &[&["message"]])).map(|line| {
      let line = clean_label(&line, "error");
      if line.chars().count() > 90 {
         line.chars().take(90).collect()
      } else {
         line
      }
   })
}

fn response_completed(parsed: Option<&Value>) -> bool {
   parsed.is_some_and(|root| {
      let nested = first_value(root, &[&["user_status"], &["userStatus"]]);
      let status = nested.as_ref().unwrap_or(root);
      first_text(status, &[&["completed_at"], &["completedAt"]]).is_some()
   })
}

fn progress_of(status: Option<&Value>, key: &str) -> f64 {
   status
      .and_then(|status| status.get("progress"))
      .and_then(|progress| progress.get(key))
      .and_then(|value| value.get("value"))
      .and_then(|value| value.number())
      .filter(|value| value.is_finite())
      .unwrap_or(0.0)
      .max(0.0)
}

fn raw_tasks(config: &Value) -> Vec<(String, Value)> {
   for key in ["task_config_v2", "taskConfigV2", "task_config", "taskConfig"] {
      if let Some(tasks) = field(config, &[key, "tasks"]) {
         let found = tasks.entries();
         if !found.is_empty() {
            return found;
         }
      }
   }
   Vec::new()
}

fn first_id(value: &Value, paths: &[&[&str]]) -> Option<String> {
   paths.iter().find_map(|path| {
      let found = field(value, path)?;
      found
         .text()
         .filter(|text| !text.trim().is_empty())
         .or_else(|| found.unsigned().map(|number| number.to_string()))
         .or_else(|| found.integer().map(|number| number.to_string()))
   })
}

fn task_app_id(config: &Value, task: &Value) -> Option<String> {
   let from_task = task
      .get("applications")
      .and_then(|apps| apps.items().into_iter().next())
      .and_then(|app| first_id(&app, &[&["id"], &["application_id"]]));
   from_task.or_else(|| config.get("application").and_then(|app| first_id(&app, &[&["id"]])))
}

fn pick_task(config: &Value, status: Option<&Value>) -> AutoTask {
   let tasks = raw_tasks(config);
   let keys = tasks
      .iter()
      .map(|(key, _)| key.as_str())
      .collect::<Vec<_>>()
      .join("+");
   for key in ["WATCH_VIDEO", "WATCH_VIDEO_ON_MOBILE"] {
      if let Some((_, task)) = tasks.iter().find(|(found, _)| found == key) {
         let target = first_number(task, &[&["target"]]).unwrap_or(0.0);
         if target > 0.0 {
            return AutoTask::Video {
               key: key.to_owned(),
               target,
               current: progress_of(status, key),
            };
         }
      }
   }
   if let Some((_, task)) = tasks.iter().find(|(found, _)| found == "PLAY_ON_DESKTOP") {
      let target = first_number(task, &[&["target"]]).unwrap_or(0.0);
      if target > 0.0 {
         if let Some(app_id) = task_app_id(config, task) {
            return AutoTask::Play {
               app_id,
               target,
               current: progress_of(status, "PLAY_ON_DESKTOP"),
            };
         }
         return AutoTask::Unsupported {
            keys: if keys.is_empty() { "no task".to_owned() } else { keys },
         };
      }
   }
   if let Some((_, task)) = tasks.iter().find(|(found, _)| found == "STREAM_ON_DESKTOP") {
      let target = first_number(task, &[&["target"]]).unwrap_or(0.0);
      if target > 0.0 {
         if let Some(app_id) = task_app_id(config, task)
            && app_id.bytes().all(|byte| byte.is_ascii_digit())
         {
            return AutoTask::Stream {
               app_id,
               target,
               current: progress_of(status, "STREAM_ON_DESKTOP"),
            };
         }
         return AutoTask::Unsupported {
            keys: if keys.is_empty() { "no task".to_owned() } else { keys },
         };
      }
   }
   if let Some((_, task)) = tasks.iter().find(|(found, _)| found == "ACHIEVEMENT_IN_ACTIVITY") {
      let target = first_number(task, &[&["target"]]).unwrap_or(0.0);
      if target > 0.0 {
         if let Some(app_id) = task_app_id(config, task)
            && app_id.bytes().all(|byte| byte.is_ascii_digit())
         {
            return AutoTask::Achievement { app_id, target };
         }
         return AutoTask::Unsupported {
            keys: if keys.is_empty() { "no task".to_owned() } else { keys },
         };
      }
   }
   AutoTask::Unsupported {
      keys: if keys.is_empty() { "no task".to_owned() } else { keys },
   }
}

fn url_encode(text: &str) -> String {
   let mut out = String::with_capacity(text.len());
   for byte in text.bytes() {
      if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
         out.push(char::from(byte));
      } else {
         out.push_str(&format!("%{byte:02X}"));
      }
   }
   out
}

fn hex_digit(byte: u8) -> Option<u8> {
   match byte {
      b'0'..=b'9' => Some(byte - b'0'),
      b'a'..=b'f' => Some(byte - b'a' + 10),
      b'A'..=b'F' => Some(byte - b'A' + 10),
      _ => None,
   }
}

fn percent_decode(text: &str) -> String {
   let bytes = text.as_bytes();
   let mut out = Vec::with_capacity(bytes.len());
   let mut at = 0;
   while at < bytes.len() {
      if bytes[at] == b'%'
         && at + 2 < bytes.len()
         && let (Some(high), Some(low)) = (hex_digit(bytes[at + 1]), hex_digit(bytes[at + 2]))
      {
         out.push(high * 16 + low);
         at += 3;
      } else {
         out.push(bytes[at]);
         at += 1;
      }
   }
   String::from_utf8_lossy(&out).into_owned()
}

fn authorization_code(location: &str) -> Option<String> {
   let query = location
      .split_once('?')
      .map_or(location, |(_, rest)| rest)
      .split('#')
      .next()
      .unwrap_or("");
   query.split('&').find_map(|pair| {
      let (key, value) = pair.split_once('=')?;
      (key == "code")
         .then(|| percent_decode(value))
         .filter(|code| !code.is_empty())
   })
}

fn api_reason(parsed: Option<&Value>, status: u16) -> String {
   parsed
      .and_then(|root| {
         first_text(root, &[&["message"]])
            .or_else(|| first_text(root, &[&["error"]]))
      })
      .map_or_else(
         || format!("HTTP {status}"),
         |line| {
            let clean = clean_label(&line, "error");
            if clean.chars().count() > 90 {
               clean.chars().take(90).collect()
            } else {
               clean
            }
         },
      )
}

async fn discord_json(
   method: WriteMethod,
   path: String,
   body: Option<String>,
) -> Result<(u16, Option<Value>), String> {
   let response = send(Write {
      method,
      path,
      body,
   })
   .await
   .map_err(|error| format!("{error:?}"))?;
   Ok((response.status, Value::parse(&response.body)))
}

/// The ids of OAuth grants this app already has on the signed-in account.
async fn oauth_grants_for(app_id: &str) -> Result<HashSet<String>, String> {
   let response = get("/oauth2/tokens".to_owned())
      .await
      .map_err(|error| format!("{error:?}"))?;
   if !(200..300).contains(&response.status) {
      return Err(format!("HTTP {}", response.status));
   }
   let root = Value::parse(&response.body).ok_or_else(|| "unreadable token list".to_owned())?;
   let mut ids = HashSet::new();
   for token in root.items() {
      if first_id(&token, &[&["application", "id"]]).as_deref() == Some(app_id)
         && let Some(id) = first_id(&token, &[&["id"]])
      {
         ids.insert(id);
      }
   }
   Ok(ids)
}

/// Revokes only grants for `app_id` that were not in the snapshot taken before authorizing.
async fn cleanup_oauth_grants(
   app_id: &str,
   before: &HashSet<String>,
   account: u64,
) -> Result<(), String> {
   if current_user() != Some(account) {
      return Err("account changed; left OAuth grants alone".to_owned());
   }
   let after = oauth_grants_for(app_id)
      .await
      .map_err(|error| format!("could not list grants again ({error})"))?;
   for id in after {
      if before.contains(&id) {
         continue;
      }
      if id.is_empty() || !id.bytes().all(|byte| byte.is_ascii_alphanumeric()) {
         return Err("a new grant id had an unexpected form; left it alone".to_owned());
      }
      let (status, parsed) = discord_json(WriteMethod::Delete, format!("/oauth2/tokens/{id}"), None)
         .await
         .map_err(|error| format!("revoking a new grant failed: {error}"))?;
      if !(200..300).contains(&status) {
         return Err(format!(
            "revoking a new grant failed ({})",
            api_reason(parsed.as_ref(), status)
         ));
      }
   }
   Ok(())
}

async fn discordsays_post(
   url: String,
   headers: Vec<(String, String)>,
   body: String,
) -> Result<(u16, Option<Value>), String> {
   let request = HttpRequest {
      method: HttpMethod::Post,
      url,
      headers,
      body: Some(body.into_bytes()),
   };
   let response = fetch_with_redirects(request, Vec::new())
      .await
      .map_err(|error| format!("{error:?}"))?;
   let text = String::from_utf8_lossy(&response.body);
   Ok((response.status, Value::parse(&text)))
}

/// Discord Says OAuth bypass for ACHIEVEMENT_IN_ACTIVITY quests. Follows Orion's flow:
/// authorize the quest's app through the signed-in session, take a proxy ticket, exchange the
/// code on the app's discordsays host, report the target progress, and revoke only any grant
/// this flow created. No tokens, codes, tickets or grant ids are logged or stored.
async fn achievement_bypass(
   app_id: &str,
   quest_id: &str,
   target: f64,
   name: &str,
) -> Result<(), String> {
   let Some(account) = current_user() else {
      return Err("Discord account identity is unavailable".to_owned());
   };
   let before = oauth_grants_for(app_id).await.map_err(|error| {
      format!("could not snapshot existing OAuth grants ({error}); stopped before authorizing")
   })?;
   if current_user() != Some(account) {
      return Err("account changed before authorizing; stopped".to_owned());
   }
   let flow = achievement_flow(app_id, quest_id, target).await;
   let cleanup = cleanup_oauth_grants(app_id, &before, account).await;
   if let Err(error) = cleanup {
      warn_once(
         format!("cleanup:{quest_id}"),
         &format!("auto: OAuth grant cleanup for '{name}' failed: {error}"),
      );
   }
   flow
}

async fn achievement_flow(app_id: &str, quest_id: &str, target: f64) -> Result<(), String> {
   let scope = url_encode("identify applications.commands applications.entitlements");
   let authorize_path =
      format!("/oauth2/authorize?response_type=code&client_id={app_id}&scope={scope}");
   let authorize_body = r#"{"permissions":"0","authorize":true,"integration_type":1,"location_context":{"guild_id":"10000","channel_id":"10000","channel_type":10000}}"#.to_owned();
   let (status, parsed) = discord_json(WriteMethod::Post, authorize_path, Some(authorize_body)).await?;
   if !(200..300).contains(&status) {
      return Err(format!(
         "OAuth authorize failed ({})",
         api_reason(parsed.as_ref(), status)
      ));
   }
   let location = parsed
      .as_ref()
      .and_then(|root| first_text(root, &[&["location"]]))
      .ok_or_else(|| "OAuth authorize returned no location".to_owned())?;
   let code = authorization_code(&location)
      .ok_or_else(|| "OAuth authorize returned no code".to_owned())?;

   let (status, parsed) = discord_json(
      WriteMethod::Post,
      format!("/applications/{app_id}/proxy-tickets"),
      Some("{}".to_owned()),
   )
   .await?;
   if !(200..300).contains(&status) {
      if parsed
         .as_ref()
         .and_then(|root| first_number(root, &[&["code"]]))
         .is_some_and(|code| (code - 50_165.0).abs() < 0.5)
      {
         return Err("activity is age-gated or delisted (50165)".to_owned());
      }
      return Err(format!(
         "proxy ticket failed ({})",
         api_reason(parsed.as_ref(), status)
      ));
   }
   let ticket = parsed
      .as_ref()
      .and_then(|root| first_text(root, &[&["ticket"]]))
      .ok_or_else(|| "no proxy ticket in response".to_owned())?;
   let referrer = format!(
      "https://{app_id}.discordsays.com/?instance_id=example-cl-instance&platform=desktop&discord_proxy_ticket={}",
      url_encode(&ticket)
   );

   let auth_url = format!("https://{app_id}.discordsays.com/.proxy/acf/authorize");
   let auth_headers = vec![
      ("Content-Type".to_owned(), "application/json".to_owned()),
      ("X-Discord-Quest-ID".to_owned(), quest_id.to_owned()),
      ("Referer".to_owned(), referrer.clone()),
   ];
   let auth_body = format!("{{\"code\":{}}}", json_string(&code));
   let (status, parsed) = discordsays_post(auth_url, auth_headers, auth_body).await?;
   if !(200..300).contains(&status) {
      return Err(format!(
         "Discord Says authorize failed ({})",
         api_reason(parsed.as_ref(), status)
      ));
   }
   let token = parsed
      .as_ref()
      .and_then(|root| first_text(root, &[&["token"]]))
      .ok_or_else(|| "Discord Says returned no token".to_owned())?;

   let progress_url = format!("https://{app_id}.discordsays.com/.proxy/acf/quest/progress");
   let progress_value = if (target - target.round()).abs() < 1e-9 {
      format!("{:.0}", target)
   } else {
      format!("{target}")
   };
   let progress_body = format!(
      "{{\"progress\":{progress_value},\"quest_id\":{}}}",
      json_string(quest_id)
   );
   let progress_headers = vec![
      ("Content-Type".to_owned(), "application/json".to_owned()),
      ("X-Auth-Token".to_owned(), token),
      ("X-Discord-Quest-ID".to_owned(), quest_id.to_owned()),
      ("Referer".to_owned(), referrer),
   ];
   let (status, parsed) = discordsays_post(progress_url, progress_headers, progress_body).await?;
   if !(200..300).contains(&status) {
      return Err(format!(
         "Discord Says progress failed ({})",
         api_reason(parsed.as_ref(), status)
      ));
   }
   Ok(())
}

fn warn_once(key: String, message: &str) {
   let fresh = AUTO.with_borrow_mut(|state| state.logged.insert(key));
   if fresh {
      write(Level::Warn, message);
   }
}

fn info_once(key: String, message: &str) {
   let fresh = AUTO.with_borrow_mut(|state| state.logged.insert(key));
   if fresh {
      write(Level::Info, message);
   }
}

/// Builds a stream key for STREAM_ON_DESKTOP heartbeats in Discord's `type:location:owner`
/// format. Prefers a DM call (`call:<channelId>:<ownerId>`), with a guild voice/text channel
/// fallback (`guild:<guildId>:<channelId>:<ownerId>`). The key is kept in memory only.
async fn resolve_stream_key() -> Result<String, String> {
   let Some(owner) = current_user() else {
      return Err("Discord account identity is unavailable".to_owned());
   };
   if let Ok(response) = get("/users/@me/channels".to_owned()).await
      && (200..300).contains(&response.status)
      && let Some(root) = Value::parse(&response.body)
   {
      for channel in root.items() {
         if let Some(channel_id) = first_id(&channel, &[&["id"]])
            && channel_id.bytes().all(|byte| byte.is_ascii_digit())
         {
            return Ok(format!("call:{channel_id}:{owner}"));
         }
      }
   }
   if let Ok(response) = get("/users/@me/guilds".to_owned()).await
      && (200..300).contains(&response.status)
      && let Some(root) = Value::parse(&response.body)
   {
      for guild in root.items() {
         let Some(guild_id) = first_id(&guild, &[&["id"]]) else {
            continue;
         };
         if !guild_id.bytes().all(|byte| byte.is_ascii_digit()) {
            continue;
         }
         if let Ok(response) = get(format!("/guilds/{guild_id}/channels")).await
            && (200..300).contains(&response.status)
            && let Some(channels) = Value::parse(&response.body)
         {
            let mut fallback = None;
            for channel in channels.items() {
               let Some(channel_id) = first_id(&channel, &[&["id"]]) else {
                  continue;
               };
               if !channel_id.bytes().all(|byte| byte.is_ascii_digit()) {
                  continue;
               }
               let is_voice = channel
                  .get("type")
                  .and_then(|kind| kind.number())
                  .is_some_and(|kind| (kind - 2.0).abs() < 0.5);
               if is_voice {
                  return Ok(format!("guild:{guild_id}:{channel_id}:{owner}"));
               }
               fallback.get_or_insert(channel_id);
            }
            if let Some(channel_id) = fallback {
               return Ok(format!("guild:{guild_id}:{channel_id}:{owner}"));
            }
         }
      }
   }
   Err("no DM or guild channel is available to build a stream key".to_owned())
}

async fn auto_step() -> u64 {
   let auto_accept = switch_on(AUTO_ACCEPT_KEY, false);
   let auto_complete = switch_on(AUTO_COMPLETE_KEY, false);
   let auto_claim = switch_on(AUTO_CLAIM_KEY, false);
   let orb_only = switch_on(ORB_ONLY_KEY, true);
   let on = auto_accept || auto_complete || auto_claim;
   let changed = AUTO.with_borrow_mut(|state| {
      if state.was_on == Some(on) {
         None
      } else {
         state.was_on = Some(on);
         Some(on)
      }
   });
   if let Some(on) = changed {
      if on {
         write(
            Level::Info,
            &format!(
               "auto: on (accept={auto_accept}, complete={auto_complete}, claim={auto_claim}, orb_only={orb_only})"
            ),
         );
      } else {
         write(Level::Info, "auto: off");
      }
   }
   if !on {
      return 15_000;
   }
   let entries = match fetch_quest_entries().await {
      Ok(entries) => entries,
      Err(error) => {
         warn_once(
            "fetch".to_owned(),
            &format!("auto: could not read quests ({error:?})"),
         );
         return 30_000;
      },
   };
   let now_ms = now();
   let mut wait = IDLE_POLL_MS;
   let mut jobs = false;
   for entry in &entries {
      let Some(id) = first_text(entry, &[&["id"]]) else {
         continue;
      };
      if id.is_empty() || !id.bytes().all(|byte| byte.is_ascii_digit()) {
         continue;
      }
      let Some(config) = entry.get("config") else {
         continue;
      };
      let orb_total = parse_rewards(&config).1;
      if orb_only && orb_total == 0 {
         continue;
      }
      let status = first_value(entry, &[&["user_status"], &["userStatus"]]);
      let enrolled = status.as_ref().is_some_and(|status| {
         first_text(status, &[&["enrolled_at"], &["enrolledAt"]]).is_some()
            || status
               .get("progress")
               .is_some_and(|progress| !progress.entries().is_empty())
      });
      let completed = status
         .as_ref()
         .and_then(|status| first_text(status, &[&["completed_at"], &["completedAt"]]))
         .is_some();
      let claimed = status
         .as_ref()
         .and_then(|status| first_text(status, &[&["claimed_at"], &["claimedAt"]]))
         .is_some();
      let expires_ms = first_text(&config, &[&["expires_at"], &["expiresAt"]])
         .and_then(|raw| parse_timestamp_ms(&raw));
      let expired = expires_ms
         .is_some_and(|ms| ms <= i64::try_from(now_ms).unwrap_or(i64::MAX));
      let sealed = first_text(entry, &[&["traffic_metadata_sealed"], &["trafficMetadataSealed"]]);
      let raw_name = first_text(&config, &[
         &["messages", "quest_name"],
         &["messages", "questName"],
         &["messages", "game_title"],
         &["messages", "gameTitle"],
         &["messages", "name"],
      ]);
      let name = clean_label(raw_name.as_deref().unwrap_or("quest"), "quest");
      if auto_claim && completed && !claimed {
         let already = AUTO.with_borrow(|state| state.claim_tried.contains(&id));
         if !already {
            AUTO.with_borrow_mut(|state| {
               state.claim_tried.insert(id.clone());
            });
            let body = claim_body(sealed.as_deref());
            match post_json(format!("/quests/{id}/claim-reward"), body).await {
               Ok((status, _parsed)) if (200..300).contains(&status) => {
                  write(Level::Info, &format!("auto: claimed the reward for '{name}'"));
               }
               Ok((status, parsed)) => {
                  let reason = error_text(parsed.as_ref()).unwrap_or_else(|| format!("HTTP {status}"));
                  write(
                     Level::Warn,
                     &format!("auto: could not claim '{name}' ({reason}); claim it by hand in Discord"),
                  );
               }
               Err(error) => {
                  write(Level::Warn, &format!("auto: claim for '{name}' failed: {error}"));
               }
            }
            wait = wait.min(9_000);
         }
      }
      if expired || completed {
         continue;
      }
      if auto_accept && !enrolled {
         let body = enroll_body(sealed.as_deref());
         match post_json(format!("/quests/{id}/enroll"), body).await {
            Ok((status, _parsed)) if (200..300).contains(&status) => {
               write(Level::Info, &format!("auto: accepted '{name}'"));
            }
            Ok((status, parsed)) => {
               let reason = error_text(parsed.as_ref()).unwrap_or_else(|| format!("HTTP {status}"));
               warn_once(
                  format!("accept:{id}"),
                  &format!("auto: could not accept '{name}' ({reason})"),
               );
            }
            Err(error) => {
               warn_once(
                  format!("accept:{id}"),
                  &format!("auto: accept for '{name}' failed: {error}"),
               );
            }
         }
         wait = wait.min(9_000);
         continue;
      }
      if !enrolled {
         continue;
      }
      if !auto_complete {
         continue;
      }
      match pick_task(&config, status.as_ref()) {
         AutoTask::Video { key, target, current } => {
            jobs = true;
            let last = AUTO.with_borrow(|state| state.last_video.get(&id).copied());
            let due = last.is_none_or(|at| now_ms.saturating_sub(at) >= VIDEO_GAP_MS);
            if !due {
               let left = last
                  .map_or(VIDEO_GAP_MS, |at| VIDEO_GAP_MS.saturating_sub(now_ms.saturating_sub(at)))
                  .max(1_000);
               wait = wait.min(left);
            } else if current < target {
               let timestamp = (current + 9.0).min(target);
               let body = video_body(timestamp);
               AUTO.with_borrow_mut(|state| {
                  state.last_video.insert(id.clone(), now_ms);
               });
               match post_json(format!("/quests/{id}/video-progress"), body).await {
                  Ok((status, parsed)) if (200..300).contains(&status) => {
                     if response_completed(parsed.as_ref()) {
                        write(Level::Info, &format!("auto: '{name}' is done ({key})"));
                     }
                  }
                  Ok((status, parsed)) => {
                     let reason = error_text(parsed.as_ref()).unwrap_or_else(|| format!("HTTP {status}"));
                     warn_once(
                        format!("video:{id}:{status}"),
                        &format!("auto: video progress for '{name}' failed ({reason})"),
                     );
                  }
                  Err(error) => {
                     warn_once(
                        format!("video:{id}:net"),
                        &format!("auto: video progress for '{name}' failed: {error}"),
                     );
                  }
               }
               wait = wait.min(VIDEO_GAP_MS);
            } else {
               wait = wait.min(5_000);
            }
         }
         AutoTask::Play { app_id, target, current } => {
            jobs = true;
            let last = AUTO.with_borrow(|state| state.last_beat.get(&id).copied());
            let due = last.is_none_or(|at| now_ms.saturating_sub(at) >= HEARTBEAT_GAP_MS);
            if !due {
               let left = last
                  .map_or(HEARTBEAT_GAP_MS, |at| HEARTBEAT_GAP_MS.saturating_sub(now_ms.saturating_sub(at)))
                  .max(1_000);
               wait = wait.min(left);
            } else if current < target {
               let body = heartbeat_body(&app_id);
               AUTO.with_borrow_mut(|state| {
                  state.last_beat.insert(id.clone(), now_ms);
               });
               match post_json(format!("/quests/{id}/heartbeat"), body).await {
                  Ok((status, parsed)) if (200..300).contains(&status) => {
                     if response_completed(parsed.as_ref()) {
                        write(Level::Info, &format!("auto: '{name}' is done (PLAY_ON_DESKTOP)"));
                     }
                  }
                  Ok((status, parsed)) => {
                     let reason = error_text(parsed.as_ref()).unwrap_or_else(|| format!("HTTP {status}"));
                     warn_once(
                        format!("heartbeat:{id}:{status}"),
                        &format!("auto: heartbeat for '{name}' failed ({reason})"),
                     );
                  }
                  Err(error) => {
                     warn_once(
                        format!("heartbeat:{id}:net"),
                        &format!("auto: heartbeat for '{name}' failed: {error}"),
                     );
                  }
               }
               wait = wait.min(HEARTBEAT_GAP_MS);
            } else {
               wait = wait.min(5_000);
            }
         }
         AutoTask::Stream { app_id, target, current } => {
            let blocked = AUTO.with_borrow(|state| state.stream_blocked.contains(&id));
            if !blocked {
               jobs = true;
               let last = AUTO.with_borrow(|state| state.last_beat.get(&id).copied());
               let due = last.is_none_or(|at| now_ms.saturating_sub(at) >= HEARTBEAT_GAP_MS);
               if !due {
                  let left = last
                     .map_or(HEARTBEAT_GAP_MS, |at| HEARTBEAT_GAP_MS.saturating_sub(now_ms.saturating_sub(at)))
                     .max(1_000);
                  wait = wait.min(left);
               } else if current < target {
                  let cached = AUTO.with_borrow(|state| state.stream_key.clone());
                  let key = match cached {
                     Some(key) => Ok(key),
                     None => resolve_stream_key().await,
                  };
                  match key {
                     Err(error) => {
                        AUTO.with_borrow_mut(|state| {
                           state.stream_blocked.insert(id.clone());
                        });
                        warn_once(
                           format!("streamkey:{id}"),
                           &format!("auto: cannot start stream task for '{name}' ({error})"),
                        );
                     }
                     Ok(key) => {
                        if AUTO.with_borrow(|state| state.stream_key.is_none()) {
                           AUTO.with_borrow_mut(|state| {
                              state.stream_key = Some(key.clone());
                           });
                        }
                        let body = stream_heartbeat_body(&app_id, &key);
                        AUTO.with_borrow_mut(|state| {
                           state.last_beat.insert(id.clone(), now_ms);
                        });
                        match post_json(format!("/quests/{id}/heartbeat"), body).await {
                           Ok((status, parsed)) if (200..300).contains(&status) => {
                              if response_completed(parsed.as_ref()) {
                                 write(
                                    Level::Info,
                                    &format!("auto: '{name}' is done (STREAM_ON_DESKTOP)"),
                                 );
                              }
                           }
                           Ok((status, parsed)) => {
                              let reason = error_text(parsed.as_ref()).unwrap_or_else(|| format!("HTTP {status}"));
                              if (400..500).contains(&status) && status != 408 && status != 429 {
                                 AUTO.with_borrow_mut(|state| {
                                    state.stream_blocked.insert(id.clone());
                                 });
                              }
                              warn_once(
                                 format!("stream:{id}:{status}"),
                                 &format!(
                                    "auto: stream heartbeat for '{name}' failed ({reason}); Discord needs a real Go Live stream with a viewer"
                                 ),
                              );
                           }
                           Err(error) => {
                              warn_once(
                                 format!("stream:{id}:net"),
                                 &format!("auto: stream heartbeat for '{name}' failed: {error}"),
                              );
                           }
                        }
                        wait = wait.min(HEARTBEAT_GAP_MS);
                     }
                  }
               } else {
                  wait = wait.min(5_000);
               }
            }
         }
         AutoTask::Achievement { app_id, target } => {
            let tried = AUTO.with_borrow(|state| state.achievement_tried.contains(&id));
            if !tried {
               AUTO.with_borrow_mut(|state| {
                  state.achievement_tried.insert(id.clone());
               });
               match achievement_bypass(&app_id, &id, target, &name).await {
                  Ok(()) => {
                     write(
                        Level::Info,
                        &format!(
                           "auto: '{name}' is done (ACHIEVEMENT_IN_ACTIVITY via Discord Says)"
                        ),
                     );
                     wait = wait.min(9_000);
                  }
                  Err(error) => {
                     warn_once(
                        format!("achievement:{id}"),
                        &format!("auto: could not complete '{name}' via Discord Says ({error})"),
                     );
                  }
               }
            }
         }
         AutoTask::Unsupported { keys } => {
            info_once(
               format!("skip:{id}"),
               &format!("auto: '{name}' has no task this plugin can complete ({keys})"),
            );
         }
      }
   }
   if jobs {
      wait.clamp(1_000, IDLE_POLL_MS)
   } else {
      IDLE_POLL_MS
   }
}

async fn auto_loop() {
   loop {
      let wait = auto_step().await;
      let ms = u32::try_from(wait.clamp(1_000, IDLE_POLL_MS)).unwrap_or(60_000);
      sleep(ms).await;
   }
}

struct DiscordQuests;

#[sunbird_sdk::plugin(
   tags: Hook,
   grants: [discord_read, discord_write, http],
   description: "Quest board with optional auto-accept and auto-complete (including stream and achievement activities) for Orb quests",
   version: "0.4.1",
   author: "Plyxen",
)]
impl Plugin for DiscordQuests {
   async fn init() -> Result<(), String> {
      defer(Hook::Auto.into(), 0);
      let command = declare_command(
         Hook::QuestsCommand.into(),
         "quests",
         "Opens your quest board",
         None,
         &command_shape(),
      )
      .map_err(|error| format!("/quests could not be registered: {error:?}"))?;
      COMMAND.set(Some(command));
      settings::define(&[
         Spec {
            key:         AUTO_ACCEPT_KEY.to_owned(),
            title:       "Auto-accept Orb quests".to_owned(),
            description: Some(
               "Accepts active Orb quests through Discord's /quests/{id}/enroll request. Off by default. Discord has been restricting accounts for quest automation."
                  .to_owned(),
            ),
            kind:        Kind::Switch(SwitchSpec {
               default: false,
               holds:   None,
            }),
         },
         Spec {
            key:         AUTO_COMPLETE_KEY.to_owned(),
            title:       "Auto-complete Orb quests".to_owned(),
            description: Some(
               "Completes accepted Orb quests: sends watch progress, desktop-play and stream heartbeats, and completes achievement-in-activity quests through the app's Discord Says backend (temporary OAuth grant, revoked after each quest). Off by default. This misrepresents activity to Discord and can get your account's Quests restricted."
                  .to_owned(),
            ),
            kind:        Kind::Switch(SwitchSpec {
               default: false,
               holds:   None,
            }),
         },
         Spec {
            key:         AUTO_CLAIM_KEY.to_owned(),
            title:       "Auto-claim rewards".to_owned(),
            description: Some(
               "Claims completed Orb quests. Discord may ask for a captcha; claim those by hand in Discord."
                  .to_owned(),
            ),
            kind:        Kind::Switch(SwitchSpec {
               default: false,
               holds:   None,
            }),
         },
         Spec {
            key:         ORB_ONLY_KEY.to_owned(),
            title:       "Orb quests only".to_owned(),
            description: Some(
               "Only accept, complete and claim quests that pay Orbs. On by default."
                  .to_owned(),
            ),
            kind:        Kind::Switch(SwitchSpec {
               default: true,
               holds:   None,
            }),
         },
         Spec {
            key:         "open".to_owned(),
            title:       "Open quest board".to_owned(),
            description: Some(
               "Reads your current quests from Discord and opens the quest board".to_owned(),
            ),
            kind:        Kind::Button(None),
         },
      ]);
      Ok(())
   }

   async fn invoked(_tag: Hook, invocation: Invocation, _place: Place) -> Outcome {
      open_from_entry(chosen_view(&invocation)).await
   }

   async fn account_switched(user: u64) {
      SWITCHES.set(SWITCHES.get().wrapping_add(1));
      // Closes a board with the account before's quests, and opens it again
      // as `user` unless a request to open it is waiting already.
      let closed = BOARD
         .with_borrow_mut(|slot| slot.take_if(|board| board.account != Some(user)))
         .map(|board| board.view);
      if let Some(view) = closed
         && OPENING.get().is_none()
         && let Outcome::Reply(message) = open_from_entry(view).await
      {
         toast(&message);
      }
   }

   async fn setting_pressed(key: String) {
      if key == "open"
         && let Outcome::Reply(message) = open_from_entry(QuestView::Active).await
      {
         toast(&message);
      }
   }

   async fn ui_event(tag: Hook, event: Event, _place: Place) {
      if matches!(event, Event::Dismissed) {
         if tag == Hook::Root {
            // Closing the board also calls off a request to show it.
            OPENING.set(None);
            BOARD.with_borrow_mut(|slot| *slot = None);
         }
         return;
      }
      if !matches!(event, Event::Press) {
         return;
      }
      match tag {
         Hook::FilterActive => change_view(QuestView::Active),
         Hook::FilterReady => change_view(QuestView::Ready),
         Hook::FilterOrbs => change_view(QuestView::Orbs),
         Hook::FilterAll => change_view(QuestView::All),
         Hook::Refresh => refresh_board().await,
         Hook::Root | Hook::QuestsCommand | Hook::Auto => {},
      }
   }

   async fn deferred(tag: Hook, lifetime: u64) {
      if tag == Hook::Auto {
         auto_loop().await;
         return;
      }
      if tag != Hook::Root {
         return;
      }
      loop {
         // Each board starts its own loop; the loop ends with its board, even
         // when a new board is already open.
         let open = BOARD.with_borrow(|slot| {
            slot
               .as_ref()
               .is_some_and(|board| board.lifetime == lifetime)
         });
         if !open {
            return;
         }
         let result = BOARD.with_borrow_mut(|slot| {
            let Some(board) = slot.as_mut().filter(|board| board.lifetime == lifetime) else {
               return Ok(());
            };
            rerender(board)
         });
         if let Err(error) = result {
            write(
               Level::Warn,
               &format!("could not tick the quest board: {error}"),
            );
         }
         sleep(60_000).await;
      }
   }
}
