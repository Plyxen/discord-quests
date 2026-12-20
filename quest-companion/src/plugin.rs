use std::cell::RefCell;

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
   host::now,
   json::Value,
   log::{
      Level,
      write,
   },
   settings::{
      self,
      Kind,
      Spec,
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
const PAGE_TITLE: &str = "Quest Companion";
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

async fn fetch_quests() -> Result<Vec<Quest>, FetchError> {
   let response = get(QUEST_PATH.to_owned())
      .await
      .map_err(|_| FetchError::Request)?;
   if !(200..300).contains(&response.status) {
      return Err(FetchError::Http(response.status));
   }
   let json = Value::parse(&response.body).ok_or(FetchError::Data)?;
   let entries = json.get("quests").ok_or(FetchError::Data)?.items();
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
         "Read-only. Progress comes from your normal Discord activity.",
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
                  "Quest Companion couldn't open the board ({error})."
               ))
            },
         }
      },
      Err(error) => {
         write(Level::Warn, &format!("quest request failed: {error:?}"));
         Outcome::Reply(format!("Quest Companion: {}", error.user_message()))
      },
   }
}

struct QuestCompanion;

#[sunbird_sdk::plugin(
   tags: Hook,
   grants: [discord_read],
   description: "Read-only quest board with progress, rewards, and deadlines",
   version: "0.1.0",
   author: "Plyxen",
)]
impl Plugin for QuestCompanion {
   async fn init() -> Result<(), String> {
      let command = declare_command(
         Hook::QuestsCommand.into(),
         "quests",
         "Opens your read-only quest board",
         None,
         &command_shape(),
      )
      .map_err(|error| format!("/quests could not be registered: {error:?}"))?;
      COMMAND.set(Some(command));
      settings::define(&[Spec {
         key:         "open".to_owned(),
         title:       "Open quest board".to_owned(),
         description: Some(
            "Reads your current quests from Discord and opens the read-only board".to_owned(),
         ),
         kind:        Kind::Button(None),
      }]);
      Ok(())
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
