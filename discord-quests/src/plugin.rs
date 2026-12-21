use std::{
   cell::RefCell,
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
      defer,
      now,
      sleep,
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
}

struct Board {
   _mounted: Mounted,
   scroll:   Node,
   list:     Node,
   summary:  Node,
   filters:  [(QuestView, Node); 4],
   view:     QuestView,
   quests:   Vec<Quest>,
}

thread_local! {
   static COMMAND: RefCell<Option<Command>> = const { RefCell::new(None) };
   static BOARD: RefCell<Option<Board>> = const { RefCell::new(None) };
   static AUTO: RefCell<AutoState> = RefCell::new(AutoState::default());
}

#[derive(Debug)]
enum FetchError {
   Request,
   Http(u16),
   Data,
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
            "Discord did not allow this session to read your quests. Try again once the client has finished loading."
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
   Ok(json.get("quests").ok_or(FetchError::Data)?.items())
}

async fn fetch_quests() -> Result<Vec<Quest>, FetchError> {
   let entries = fetch_quest_entries().await?;
   Ok(entries
      .iter()
      .enumerate()
      .map(|(index, entry)| parse_quest(entry, index))
      .collect())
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
   let name = clean_label(raw_name.as_deref().unwrap_or("Untitled quest"), "Untitled quest");
   let config = entry.get("config");
   let (rewards, orb_total) = config
      .as_ref()
      .map(parse_rewards)
      .unwrap_or_else(|| (Vec::new(), 0));

   let status = first_value(entry, &[&["user_status"], &["userStatus"]]);
   let tasks = config
      .as_ref()
      .map(|config| parse_tasks(config, status.as_ref()))
      .unwrap_or_default();
   let expires_at_ms = config
      .as_ref()
      .and_then(|config| first_text(config, &[&["expires_at"], &["expiresAt"]]))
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
      let orbs = non_empty_number(first_number(&reward, &[
         &["orb_quantity"],
         &["orbQuantity"],
      ]))
      .map_or(0, |amount| amount.round() as u64);
      let raw_name = first_text(&reward, &[
         &["messages", "name"],
         &["name"],
         &["messages", "title"],
      ]);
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

fn parse_tasks(config: &Value, status: Option<&Value>) -> Vec<Task> {
   let mut entries = Vec::new();
   for key in ["task_config_v2", "taskConfigV2", "task_config", "taskConfig"] {
      if let Some(tasks) = field(config, &[key, "tasks"]) {
         let found = tasks.entries();
         if !found.is_empty() {
            entries = found;
            break;
         }
      }
   }
   let stream_progress = status.and_then(|status| {
      non_empty_number(first_number(status, &[
         &["stream_progress_seconds"],
         &["streamProgressSeconds"],
      ]))
   });
   let progress = status.and_then(|status| status.get("progress"));
   entries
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
      .collect()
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

fn build_quest_list(
   quests: &[Quest],
   view: QuestView,
   now_ms: u64,
) -> Result<Node, String> {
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
         meta.push(deadline_text(quest.expires_at_ms, now_ms));
      }
      let other = quest.other_task_labels();
      if !other.is_empty() {
         meta.push(format!("Other options: {}", other.join(", ")));
      }
      card.insert(&text_node(&meta.join(" · "), TextStyle::Muted)?, None);
      list.insert(&card, None);
   }
   Ok(list)
}

fn rerender(board: &mut Board) -> Result<(), String> {
   let now_ms = now();
   let new_list = build_quest_list(&board.quests, board.view, now_ms)?;
   let _ = board
      .summary
      .update(&text_component(&summary_line(&board.quests, now_ms), TextStyle::Muted));
   for (view, node) in &board.filters {
      let _ = node.update(&filter_button(*view, *view == board.view));
   }
   board.scroll.remove(&board.list);
   board.scroll.insert(&new_list, None);
   board.list = new_list;
   Ok(())
}

fn open_board(quests: Vec<Quest>, view: QuestView) -> Result<(), String> {
   let now_ms = now();
   let root = Node::create(
      Hook::Root.into(),
      &Component::Column(stack(Space::Md, Align::Stretch, false)),
   )
   .map_err(ui_error)?;
   root.insert(&text_node("Your quests", TextStyle::Heading)?, None);

   let filter_row = Node::create(
      0,
      &Component::Row(stack(Space::Sm, Align::Center, true)),
   )
   .map_err(ui_error)?;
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
            label: "Refresh".to_owned(),
            icon: None,
            style: ButtonStyle::Secondary,
            active: false,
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
   BOARD.set(Some(Board {
      _mounted: mounted,
      scroll,
      list,
      summary,
      filters,
      view,
      quests,
   }));
   Ok(())
}

fn show_board(quests: Vec<Quest>, view: QuestView) -> Result<(), String> {
   if BOARD.with_borrow(|slot| slot.is_some()) {
      BOARD.with_borrow_mut(|slot| {
         let Some(board) = slot.as_mut() else {
            return Ok(());
         };
         board.quests = quests;
         board.view = view;
         rerender(board)
      })
   } else {
      open_board(quests, view)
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
      write(Level::Warn, &format!("could not redraw the quest board: {error}"));
      toast("Could not redraw the quest board");
   }
}

async fn refresh_board() {
   match fetch_quests().await {
      Ok(quests) => {
         let result = BOARD.with_borrow_mut(|slot| {
            let Some(board) = slot.as_mut() else {
               return Ok(());
            };
            board.quests = quests;
            rerender(board)
         });
         if let Err(error) = result {
            write(Level::Warn, &format!("could not redraw the quest board: {error}"));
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
      .map(|view| OptionChoice {
         name:  view.label().to_owned(),
         value: ChoiceValue::Text(view.label().to_ascii_lowercase()),
      })
      .collect();
   CommandShape::Options(vec![CommandOption {
      name:        "view".to_owned(),
      description: "Which quests to show (default: Active)".to_owned(),
      kind:        OptionKind::Text,
      required:    false,
      choices,
      min_length:  Some(3),
      max_length:  Some(6),
      ..Default::default()
   }])
}

fn chosen_view(invocation: &Invocation) -> QuestView {
   invocation
      .arguments
      .iter()
      .find_map(|argument| match &argument.value {
         OptionValue::Text(value) if argument.name == "view" => QuestView::from_arg(value),
         _ => None,
      })
      .unwrap_or(QuestView::Active)
}

async fn open_from_entry(view: QuestView) -> Outcome {
   match fetch_quests().await {
      Ok(quests) => {
         let count = quests.len();
         match show_board(quests, view) {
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
               Outcome::Reply(format!(
                  "Discord Quests couldn't open the board ({error})."
               ))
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
   last_video:  HashMap<String, u64>,
   last_beat:   HashMap<String, u64>,
   claim_tried: HashSet<String>,
   logged:      HashSet<String>,
   was_on:      Option<bool>,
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

fn play_app_id(config: &Value, task: &Value) -> Option<String> {
   let from_task = task
      .get("applications")
      .and_then(|apps| apps.items().into_iter().next())
      .and_then(|app| first_text(&app, &[&["id"], &["application_id"]]));
   from_task.or_else(|| config.get("application").and_then(|app| first_text(&app, &[&["id"]])))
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
   if let Some((_, task)) = tasks.iter().find(|(found, _)| found == "PLAY_ON_DESKTOP")
      && let Some(app_id) = play_app_id(config, task)
   {
      let target = first_number(task, &[&["target"]]).unwrap_or(0.0);
      if target > 0.0 {
         return AutoTask::Play {
            app_id,
            target,
            current: progress_of(status, "PLAY_ON_DESKTOP"),
         };
      }
   }
   AutoTask::Unsupported {
      keys: if keys.is_empty() { "no task".to_owned() } else { keys },
   }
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
   grants: [discord_read, discord_write],
   description: "Quest board with optional auto-accept and auto-complete for Orb quests",
   version: "0.2.0",
   author: "Plyxen",
)]
impl Plugin for DiscordQuests {
   async fn init() -> Result<(), String> {
      defer(0, 0);
      let command = declare_command(
         Hook::QuestsCommand.into(),
         "quests",
         "Opens your read-only quest board",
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
               "Sends watch progress and desktop-play heartbeats for accepted Orb quests until they are done. Off by default. This misrepresents activity to Discord and can get your account's Quests restricted."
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

   async fn deferred(_tag: Hook, _id: u64) {
      auto_loop().await;
   }

   async fn invoked(
      _tag: Hook,
      invocation: Invocation,
      _place: Place,
   ) -> Outcome {
      open_from_entry(chosen_view(&invocation)).await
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
         Hook::Root | Hook::QuestsCommand => {},
      }
   }
}
