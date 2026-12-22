//! Pure quest model, time helpers, and presentation rules.
//!
//! Nothing here talks to Discord or to Sunbird. Keeping it that way lets the
//! same code run inside the WebAssembly plugin and under ordinary host tests.

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum QuestView {
   Active,
   Ready,
   Orbs,
   All,
}

impl QuestView {
   pub fn from_arg(value: &str) -> Option<Self> {
      match value.trim().to_ascii_lowercase().as_str() {
         "active" | "" => Some(Self::Active),
         "ready" => Some(Self::Ready),
         "orbs" => Some(Self::Orbs),
         "all" => Some(Self::All),
         _ => None,
      }
   }

   pub const fn label(self) -> &'static str {
      match self {
         Self::Active => "Active",
         Self::Ready => "Ready",
         Self::Orbs => "Orbs",
         Self::All => "All",
      }
   }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Status {
   Available,
   InProgress,
   ReadyToClaim,
   Claimed,
   Expired,
}

impl Status {
   pub const fn label(self) -> &'static str {
      match self {
         Self::Available => "Available",
         Self::InProgress => "In progress",
         Self::ReadyToClaim => "Ready to claim",
         Self::Claimed => "Claimed",
         Self::Expired => "Expired",
      }
   }

   pub const fn is_open(self) -> bool {
      matches!(self, Self::Available | Self::InProgress)
   }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Reward {
   pub name: String,
   pub orbs: u64,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Task {
   pub key:     String,
   pub target:  f64,
   pub current: f64,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Quest {
   pub id:                   String,
   pub name:                 String,
   pub rewards:              Vec<Reward>,
   pub orb_total:            u64,
   pub tasks:                Vec<Task>,
   pub expires_at_ms:        Option<i64>,
   /// When claiming the reward ends, apart from when the activity ends.
   pub rewards_expire_at_ms: Option<i64>,
   /// Whether every task is needed (Discord's `and` join), not just one of
   /// them.
   pub all_required:         bool,
   pub enrolled:             bool,
   pub completed:            bool,
   pub claimed:              bool,
}

impl Quest {
   pub fn status(&self, now_ms: u64) -> Status {
      let now = i64::try_from(now_ms).unwrap_or(i64::MAX);
      if self.claimed {
         Status::Claimed
      } else if self.completed {
         // A finished quest stays claimable after the activity ends, until
         // its reward deadline.
         if self.rewards_expire_at_ms.is_some_and(|ends| ends <= now) {
            Status::Expired
         } else {
            Status::ReadyToClaim
         }
      } else if self.expires_at_ms.is_some_and(|ends| ends <= now) {
         Status::Expired
      } else if self.enrolled {
         Status::InProgress
      } else {
         Status::Available
      }
   }

   pub fn primary_task(&self) -> Option<&Task> {
      let started = self
         .tasks
         .iter()
         .filter(|task| task.current > 0.0)
         .max_by(|left, right| {
            task_ratio(left)
               .total_cmp(&task_ratio(right))
               .then_with(|| task_priority(&right.key).cmp(&task_priority(&left.key)))
         });
      started.or_else(|| {
         self
            .tasks
            .iter()
            .min_by_key(|task| task_priority(&task.key))
      })
   }

   /// The deadline that matters to the quest: the reward's once its tasks are
   /// done, even after it passed, and the activity's before.
   pub fn deadline_ms(&self) -> Option<i64> {
      if self.completed {
         self.rewards_expire_at_ms.or(self.expires_at_ms)
      } else {
         self.expires_at_ms
      }
   }

   /// For a quest that needs every task, the ones besides the primary task
   /// that are not finished yet.
   pub fn remaining_required(&self) -> Vec<&Task> {
      let primary = self.primary_task().map(|task| task.key.as_str());
      self
         .tasks
         .iter()
         .filter(|task| Some(task.key.as_str()) != primary)
         .filter(|task| task.target <= 0.0 || task.current < task.target)
         .collect()
   }

   pub fn other_task_labels(&self) -> Vec<String> {
      let primary = self.primary_task().map(|task| task.key.as_str());
      let mut labels = Vec::new();
      for task in &self.tasks {
         if Some(task.key.as_str()) == primary {
            continue;
         }
         let label = action_label(&task.key);
         if !labels.contains(&label) {
            labels.push(label);
         }
      }
      labels
   }

   pub fn reward_text(&self) -> String {
      if self.rewards.is_empty() {
         return "Reward not listed".to_owned();
      }
      let names = self
         .rewards
         .iter()
         .map(|reward| reward.name.as_str())
         .collect::<Vec<_>>();
      names.join(", ")
   }
}

fn task_ratio(task: &Task) -> f64 {
   if task.target > 0.0 {
      (task.current / task.target).max(0.0)
   } else {
      0.0
   }
}

/// Lower values are preferred when Discord has not credited any task yet.
fn task_priority(key: &str) -> u8 {
   match key {
      "PLAY_ON_DESKTOP" => 0,
      "STREAM_ON_DESKTOP" => 1,
      "WATCH_VIDEO" => 2,
      "PLAY_ACTIVITY" => 3,
      "ACHIEVEMENT_IN_ACTIVITY" => 4,
      "WATCH_VIDEO_ON_MOBILE" => 5,
      "PLAY_ON_XBOX" => 6,
      "PLAY_ON_PLAYSTATION" => 7,
      "ACHIEVEMENT_IN_GAME" => 8,
      _ => 9,
   }
}

pub fn action_label(key: &str) -> String {
   match key {
      "PLAY_ON_DESKTOP" => "Play on desktop".to_owned(),
      "STREAM_ON_DESKTOP" => "Stream on desktop".to_owned(),
      "WATCH_VIDEO" => "Watch video".to_owned(),
      "WATCH_VIDEO_ON_MOBILE" => "Watch video on mobile".to_owned(),
      "PLAY_ACTIVITY" => "Join activity".to_owned(),
      "ACHIEVEMENT_IN_ACTIVITY" => "Earn an activity achievement".to_owned(),
      "ACHIEVEMENT_IN_GAME" => "Earn an in-game achievement".to_owned(),
      "PLAY_ON_XBOX" => "Play on Xbox".to_owned(),
      "PLAY_ON_PLAYSTATION" => "Play on PlayStation".to_owned(),
      other => {
         let mut words = other.replace('_', " ").to_ascii_lowercase();
         if let Some(first) = words.get_mut(..1) {
            first.make_ascii_uppercase();
         }
         if words.is_empty() {
            "Unknown task".to_owned()
         } else {
            words
         }
      },
   }
}

fn is_timed_task(key: &str) -> bool {
   key.contains("VIDEO") || key.starts_with("PLAY") || key.starts_with("STREAM")
}

pub fn format_duration(seconds: f64) -> String {
   let total = seconds.max(0.0).round() as u64;
   if total < 60 {
      format!("{total}s")
   } else if total < 3600 {
      let minutes = total / 60;
      let secs = total % 60;
      if secs == 0 {
         format!("{minutes}m")
      } else {
         format!("{minutes}m {secs}s")
      }
   } else {
      let hours = total / 3600;
      let minutes = total % 3600 / 60;
      if minutes == 0 {
         format!("{hours}h")
      } else {
         format!("{hours}h {minutes}m")
      }
   }
}

fn format_count(value: f64) -> String {
   let value = value.max(0.0);
   if (value - value.round()).abs() < 0.000_001 {
      format!("{:.0}", value.round())
   } else {
      let text = format!("{value:.2}");
      text.trim_end_matches('0').trim_end_matches('.').to_owned()
   }
}

pub fn task_progress(task: &Task, completed: bool) -> String {
   if completed {
      return "Done".to_owned();
   }
   if !task.target.is_finite() || task.target <= 0.0 {
      return "Progress unavailable".to_owned();
   }
   let timed = is_timed_task(&task.key);
   let amount = |value: f64| {
      if timed {
         format_duration(value)
      } else {
         format_count(value)
      }
   };
   let current = if task.current.is_finite() {
      task.current.max(0.0).min(task.target)
   } else {
      0.0
   };
   let percent = (current / task.target * 100.0).round().clamp(0.0, 100.0) as u32;
   format!(
      "{} of {} ({percent}%)",
      amount(current),
      amount(task.target)
   )
}

pub fn progress_fraction(task: &Task) -> f32 {
   if !task.target.is_finite() || task.target <= 0.0 || !task.current.is_finite() {
      return 0.0;
   }
   (task.current / task.target).clamp(0.0, 1.0) as f32
}

/// A compact span for a deadline countdown: `2d 4h`, `5h 12m`, `45m`, or `under
/// 1m`.
pub fn format_span(ms: u64) -> String {
   let seconds = ms / 1000;
   let days = seconds / 86_400;
   let hours = seconds % 86_400 / 3600;
   let minutes = seconds % 3600 / 60;
   if days > 0 {
      if hours > 0 {
         format!("{days}d {hours}h")
      } else {
         format!("{days}d")
      }
   } else if hours > 0 {
      format!("{hours}h {minutes}m")
   } else if minutes > 0 {
      format!("{minutes}m")
   } else {
      "under 1m".to_owned()
   }
}

pub fn deadline_text(expires_at_ms: Option<i64>, now_ms: u64) -> String {
   let Some(expires) = expires_at_ms else {
      return "No deadline listed".to_owned();
   };
   let now = i64::try_from(now_ms).unwrap_or(i64::MAX);
   if expires <= now {
      format!("Ended {} ago", format_span((now - expires).unsigned_abs()))
   } else {
      format!("Ends in {}", format_span((expires - now).unsigned_abs()))
   }
}

/// Collapses whitespace and control characters so a server-provided label
/// stays a single tidy line in the native UI.
pub fn clean_label(input: &str, fallback: &str) -> String {
   let mut clean = String::new();
   let mut pending_space = false;
   for ch in input.chars() {
      if ch.is_whitespace() {
         pending_space = !clean.is_empty();
         continue;
      }
      if ch.is_control() {
         continue;
      }
      if pending_space {
         clean.push(' ');
         pending_space = false;
      }
      if clean.chars().count() >= 96 {
         clean.push('…');
         break;
      }
      clean.push(ch);
   }
   if clean.is_empty() {
      fallback.to_owned()
   } else {
      clean
   }
}

/// Parses the RFC 3339 timestamps Discord uses for quest deadlines and status.
pub fn parse_timestamp_ms(input: &str) -> Option<i64> {
   let input = input.trim();
   let (date, rest) = input.split_once(['T', 't', ' '])?;
   let mut date_parts = date.split('-');
   let year = date_parts.next()?.parse::<i64>().ok()?;
   let month = date_parts.next()?.parse::<u32>().ok()?;
   let day = date_parts.next()?.parse::<u32>().ok()?;
   if date_parts.next().is_some() || !(1..=12).contains(&month) {
      return None;
   }
   // Bound the year so `days_from_civil`'s multiplications cannot overflow.
   if !(-9999..=9999).contains(&year) {
      return None;
   }
   if day == 0 || day > days_in_month(year, month) {
      return None;
   }

   let zone_at = rest.find(['Z', 'z', '+', '-'])?;
   let (time, zone) = rest.split_at(zone_at);
   let zone = zone.trim();
   let offset_seconds = if zone.eq_ignore_ascii_case("z") {
      0
   } else {
      let sign = if zone.starts_with('-') { -1_i64 } else { 1 };
      let digits = zone.get(1..)?;
      let (hours, minutes) = if let Some((hours, minutes)) = digits.split_once(':') {
         (hours.parse::<i64>().ok()?, minutes.parse::<i64>().ok()?)
      } else if digits.len() == 4 {
         (
            digits.get(..2)?.parse::<i64>().ok()?,
            digits.get(2..)?.parse::<i64>().ok()?,
         )
      } else {
         return None;
      };
      if !(0..=23).contains(&hours) || !(0..=59).contains(&minutes) {
         return None;
      }
      sign * (hours * 3600 + minutes * 60)
   };

   let (clock, fraction) = match time.split_once('.') {
      Some((clock, fraction)) => (clock, Some(fraction)),
      None => (time, None),
   };
   let mut clock_parts = clock.split(':');
   let hour = clock_parts.next()?.parse::<i64>().ok()?;
   let minute = clock_parts.next()?.parse::<i64>().ok()?;
   let second = clock_parts.next()?.parse::<i64>().ok()?;
   if clock_parts.next().is_some()
      || !(0..=23).contains(&hour)
      || !(0..=59).contains(&minute)
      || !(0..=59).contains(&second)
   {
      return None;
   }
   let millis = match fraction {
      None => 0,
      Some(fraction) => {
         if fraction.is_empty()
            || fraction.len() > 9
            || !fraction.bytes().all(|b| b.is_ascii_digit())
         {
            return None;
         }
         let first_three = fraction.get(..3).unwrap_or(fraction);
         let padded = format!("{first_three:0<3}");
         padded.parse::<i64>().ok()?
      },
   };
   let days = days_from_civil(year, month, day);
   let seconds = days
      .checked_mul(86_400)?
      .checked_add(hour * 3600 + minute * 60 + second)?
      .checked_sub(offset_seconds)?;
   seconds.checked_mul(1000)?.checked_add(millis)
}

const fn is_leap(year: i64) -> bool {
   year % 4 == 0 && (year % 100 != 0 || year % 400 == 0)
}

const fn days_in_month(year: i64, month: u32) -> u32 {
   match month {
      1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
      4 | 6 | 9 | 11 => 30,
      2 if is_leap(year) => 29,
      2 => 28,
      _ => 0,
   }
}

/// Days since 1970-01-01 for a proleptic Gregorian date.
fn days_from_civil(year: i64, month: u32, day: u32) -> i64 {
   let year = if month <= 2 { year - 1 } else { year };
   let era = if year >= 0 { year } else { year - 399 } / 400;
   let year_of_era = year - era * 400;
   let month = i64::from(month);
   let day_of_year = (153 * (month + if month > 2 { -3 } else { 9 }) + 2) / 5 + i64::from(day) - 1;
   let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
   era * 146_097 + day_of_era - 719_468
}

pub fn select_quests(quests: &[Quest], view: QuestView, now_ms: u64) -> Vec<&Quest> {
   let mut selected = quests
      .iter()
      .filter(|quest| {
         match view {
            QuestView::Active => quest.status(now_ms).is_open(),
            QuestView::Ready => quest.status(now_ms) == Status::ReadyToClaim,
            QuestView::Orbs => quest.status(now_ms).is_open() && quest.orb_total > 0,
            QuestView::All => true,
         }
      })
      .collect::<Vec<_>>();
   selected.sort_by(|left, right| {
      let view_rank = |quest: &Quest| {
         match view {
            QuestView::Active | QuestView::Orbs => {
               match quest.status(now_ms) {
                  Status::InProgress => 0_u8,
                  Status::Available => 1,
                  Status::ReadyToClaim => 2,
                  Status::Claimed => 3,
                  Status::Expired => 4,
               }
            },
            QuestView::Ready => 0,
            QuestView::All => {
               match quest.status(now_ms) {
                  Status::InProgress => 0,
                  Status::Available => 1,
                  Status::ReadyToClaim => 2,
                  Status::Claimed => 3,
                  Status::Expired => 4,
               }
            },
         }
      };
      let by_orbs = if view == QuestView::Orbs {
         right.orb_total.cmp(&left.orb_total)
      } else {
         std::cmp::Ordering::Equal
      };
      by_orbs
         .then_with(|| view_rank(left).cmp(&view_rank(right)))
         .then_with(|| {
            left
               .expires_at_ms
               .unwrap_or(i64::MAX)
               .cmp(&right.expires_at_ms.unwrap_or(i64::MAX))
         })
         .then_with(|| left.name.to_lowercase().cmp(&right.name.to_lowercase()))
         .then_with(|| left.id.cmp(&right.id))
   });
   selected
}

pub fn summary_line(quests: &[Quest], now_ms: u64) -> String {
   let active = quests
      .iter()
      .filter(|quest| quest.status(now_ms).is_open())
      .count();
   let ready = quests
      .iter()
      .filter(|quest| quest.status(now_ms) == Status::ReadyToClaim)
      .count();
   let orbs = quests
      .iter()
      .filter(|quest| {
         !quest.claimed
            && quest.status(now_ms) != Status::Claimed
            && quest.status(now_ms) != Status::Expired
      })
      .map(|quest| quest.orb_total)
      .fold(0_u64, u64::saturating_add);
   let active_label = if active == 1 { "quest" } else { "quests" };
   if orbs > 0 {
      format!("{active} active {active_label} · {ready} ready to claim · {orbs} Orbs listed")
   } else {
      format!("{active} active {active_label} · {ready} ready to claim")
   }
}

pub fn empty_message(view: QuestView) -> &'static str {
   match view {
      QuestView::Active => {
         "No active quests. Quests you have not started or finished show up here."
      },
      QuestView::Ready => "Nothing is waiting to be claimed.",
      QuestView::Orbs => "No active quests list Orb rewards.",
      QuestView::All => "Discord did not return any quests for this account.",
   }
}

#[cfg(test)]
mod tests {
   use super::*;

   fn quest(id: &str, name: &str, expires: Option<i64>, orbs: u64) -> Quest {
      Quest {
         id: id.to_owned(),
         name: name.to_owned(),
         rewards: vec![Reward {
            name: if orbs > 0 {
               format!("{orbs} Orbs")
            } else {
               "Cool hat".to_owned()
            },
            orbs,
         }],
         orb_total: orbs,
         tasks: vec![Task {
            key: "PLAY_ON_DESKTOP".to_owned(),
            target: 900.0,
            current: 0.0,
         }],
         expires_at_ms: expires,
         rewards_expire_at_ms: None,
         all_required: false,
         enrolled: false,
         completed: false,
         claimed: false,
      }
   }

   #[test]
   fn parses_utc_and_offset_timestamps() {
      assert_eq!(parse_timestamp_ms("1970-01-01T00:00:00Z"), Some(0));
      assert_eq!(
         parse_timestamp_ms("2026-12-20T13:00:00.125Z"),
         Some(1_797_771_600_125)
      );
      assert_eq!(
         parse_timestamp_ms("2026-12-20T14:00:00+01:00"),
         parse_timestamp_ms("2026-12-20T13:00:00Z")
      );
      assert_eq!(
         parse_timestamp_ms("2026-12-20T08:00:00-0500"),
         parse_timestamp_ms("2026-12-20T13:00:00Z")
      );
   }

   #[test]
   fn rejects_impossible_dates_and_clock_values() {
      for bad in [
         "2026-02-30T00:00:00Z",
         "2026-13-01T00:00:00Z",
         "2026-01-01T24:00:00Z",
         "2026-01-01T00:00:00",
         "2026-01-01T00:00:00+25:00",
         "not a date",
         "",
      ] {
         assert_eq!(parse_timestamp_ms(bad), None, "{bad}");
      }
      assert!(parse_timestamp_ms("2028-02-29T00:00:00Z").is_some());
      assert!(parse_timestamp_ms("2027-02-29T00:00:00Z").is_none());
   }

   #[test]
   fn formats_lengths_durations_and_deadlines() {
      assert_eq!(format_duration(0.0), "0s");
      assert_eq!(format_duration(45.0), "45s");
      assert_eq!(format_duration(900.0), "15m");
      assert_eq!(format_duration(752.4), "12m 32s");
      assert_eq!(format_duration(5400.0), "1h 30m");
      assert_eq!(format_span(3 * 86_400_000 + 4 * 3_600_000), "3d 4h");
      assert_eq!(format_span(5 * 3_600_000 + 12 * 60_000), "5h 12m");
      assert_eq!(format_span(45 * 60_000), "45m");
      assert_eq!(format_span(30_000), "under 1m");
      assert_eq!(deadline_text(None, 1000), "No deadline listed");
      assert_eq!(deadline_text(Some(5000), 1000), "Ends in under 1m");
      assert_eq!(deadline_text(Some(1000), 1000), "Ended under 1m ago");
   }

   #[test]
   fn formats_progress_using_task_units() {
      let timed = Task {
         key: "WATCH_VIDEO".to_owned(),
         target: 1800.0,
         current: 752.0,
      };
      assert_eq!(task_progress(&timed, false), "12m 32s of 30m (42%)");
      assert_eq!(task_progress(&timed, true), "Done");
      assert_eq!(progress_fraction(&timed), 752.0_f32 / 1800.0);
      let achievement = Task {
         key: "ACHIEVEMENT_IN_ACTIVITY".to_owned(),
         target: 1.0,
         current: 0.0,
      };
      assert_eq!(task_progress(&achievement, false), "0 of 1 (0%)");
      let over = Task {
         key: "PLAY_ACTIVITY".to_owned(),
         target: 600.0,
         current: 900.0,
      };
      assert_eq!(progress_fraction(&over), 1.0);
      assert_eq!(task_progress(&over, false), "10m of 10m (100%)");
   }

   #[test]
   fn labels_known_and_unknown_tasks() {
      assert_eq!(action_label("PLAY_ON_DESKTOP"), "Play on desktop");
      assert_eq!(action_label("WATCH_VIDEO_ON_MOBILE"), "Watch video on mobile");
      assert_eq!(action_label("NEW_TASK_KIND"), "New task kind");
      assert_eq!(action_label(""), "Unknown task");
   }

   #[test]
   fn cleans_server_labels_for_single_line_display() {
      assert_eq!(clean_label("  Play\n\tChess  ", "fallback"), "Play Chess");
      assert_eq!(clean_label("\n\t", "fallback"), "fallback");
      assert_eq!(clean_label("a\u{0000}b", "fallback"), "ab");
      assert_eq!(clean_label(&"x".repeat(200), "fallback").chars().count(), 97);
   }

   #[test]
   fn primary_task_follows_credited_progress_then_preference() {
      let mut sample = quest("1", "Sample", None, 0);
      sample.tasks = vec![
         Task {
            key: "PLAY_ON_XBOX".to_owned(),
            target: 900.0,
            current: 0.0,
         },
         Task {
            key: "WATCH_VIDEO".to_owned(),
            target: 1200.0,
            current: 0.0,
         },
         Task {
            key: "PLAY_ON_DESKTOP".to_owned(),
            target: 900.0,
            current: 0.0,
         },
      ];
      assert_eq!(sample.primary_task().unwrap().key, "PLAY_ON_DESKTOP");
      sample.tasks[2].current = 100.0;
      sample.tasks[1].current = 600.0;
      assert_eq!(sample.primary_task().unwrap().key, "WATCH_VIDEO");
      assert_eq!(sample.other_task_labels(), ["Play on Xbox", "Play on desktop"]);
   }

   #[test]
   fn statuses_cover_claim_expiry_and_enrollment() {
      let now = 10_000;
      let mut sample = quest("1", "Sample", Some(now as i64 - 1), 0);
      assert_eq!(sample.status(now), Status::Expired);
      sample.expires_at_ms = None;
      assert_eq!(sample.status(now), Status::Available);
      sample.enrolled = true;
      assert_eq!(sample.status(now), Status::InProgress);
      sample.completed = true;
      assert_eq!(sample.status(now), Status::ReadyToClaim);
      sample.claimed = true;
      assert_eq!(sample.status(now), Status::Claimed);
   }

   #[test]
   fn finished_quests_follow_the_reward_deadline() {
      let now = 10_000;
      let mut sample = quest("1", "Sample", Some(5_000), 0);
      sample.completed = true;
      assert_eq!(sample.status(now), Status::ReadyToClaim);
      assert_eq!(sample.deadline_ms(), Some(5_000));
      sample.rewards_expire_at_ms = Some(20_000);
      assert_eq!(sample.status(now), Status::ReadyToClaim);
      assert_eq!(sample.deadline_ms(), Some(20_000));
      sample.rewards_expire_at_ms = Some(10_000);
      assert_eq!(sample.status(now), Status::Expired);
      assert_eq!(sample.deadline_ms(), Some(10_000));
      sample.claimed = true;
      assert_eq!(sample.status(now), Status::Claimed);
      sample.claimed = false;
      sample.completed = false;
      assert_eq!(sample.deadline_ms(), Some(5_000));
   }

   #[test]
   fn lists_the_other_tasks_a_quest_still_needs() {
      let task = |key: &str, target: f64, current: f64| Task {
         key: key.to_owned(),
         target,
         current,
      };
      let mut sample = quest("1", "Sample", None, 0);
      sample.all_required = true;
      sample.tasks = vec![
         task("PLAY_ON_DESKTOP", 900.0, 300.0),
         task("WATCH_VIDEO", 60.0, 60.0),
         task("PLAY_ACTIVITY", 600.0, 10.0),
      ];
      assert_eq!(sample.primary_task().unwrap().key, "WATCH_VIDEO");
      let left = sample
         .remaining_required()
         .iter()
         .map(|task| task.key.as_str())
         .collect::<Vec<_>>();
      assert_eq!(left, ["PLAY_ON_DESKTOP", "PLAY_ACTIVITY"]);
   }

   #[test]
   fn views_filter_and_order_quests() {
      let now = 1_000_000_u64;
      let mut active = quest("1", "Bravo", Some(now as i64 + 5_000), 100);
      active.enrolled = true;
      let available = quest("2", "Alpha", Some(now as i64 + 9_000), 500);
      let mut ready = quest("3", "Ready", None, 200);
      ready.completed = true;
      let expired = quest("4", "Old", Some(now as i64 - 1), 999);
      let mut claimed = quest("5", "Claimed", None, 50);
      claimed.completed = true;
      claimed.claimed = true;
      let all = [available.clone(), expired.clone(), ready.clone(), active.clone(), claimed];

      let ids = |view| {
         select_quests(&all, view, now)
            .into_iter()
            .map(|quest| quest.id.as_str())
            .collect::<Vec<_>>()
      };
      assert_eq!(ids(QuestView::Active), ["1", "2"]);
      assert_eq!(ids(QuestView::Ready), ["3"]);
      assert_eq!(ids(QuestView::Orbs), ["2", "1"]);
      assert_eq!(ids(QuestView::All), ["1", "2", "3", "5", "4"]);
      assert_eq!(
         summary_line(&all, now),
         "2 active quests · 1 ready to claim · 800 Orbs listed"
      );
   }

   #[test]
   fn reward_and_empty_texts_are_readable() {
      let sample = quest("1", "Sample", None, 240);
      assert_eq!(sample.reward_text(), "240 Orbs");
      let mut bare = sample.clone();
      bare.rewards.clear();
      assert_eq!(bare.reward_text(), "Reward not listed");
      assert_eq!(
         empty_message(QuestView::Ready),
         "Nothing is waiting to be claimed."
      );
      assert_eq!(QuestView::from_arg(" ORBS "), Some(QuestView::Orbs));
      assert_eq!(QuestView::from_arg("later"), None);
   }
}
