//! Mensagens conhecidas pela interface e a ponte com o histórico virtual.

use std::cell::RefCell;
use std::rc::Rc;
use std::time::Duration;

use coss_gpui::kit::{App, Task};
use coss_gpui::{ChatHistorySource, ChatSlice};
use disgracord_protocol::ChatMessage;
use disgracord_protocol::ipc::IpcCommand;
use tokio::sync::oneshot;

use crate::ipc::Daemon;

pub type Msg = Rc<ChatMessage>;

/// Mensagens pedidas ao servidor por vez.
const PAGE: u32 = 50;
const OLDER_TIMEOUT: Duration = Duration::from_secs(20);

/// Como a lista mudou, para o histórico na tela acompanhar.
#[derive(Debug, PartialEq, Eq)]
pub enum Change {
    None,
    /// Uma mensagem nova no fim.
    Pushed,
    Updated,
    /// A janela na tela não serve mais.
    Rebuilt,
}

/// Todas as mensagens recebidas, da mais antiga para a mais nova.
#[derive(Default)]
pub struct Store {
    messages: Vec<Msg>,
    has_more: bool,
    next_before_seq: Option<i64>,
    /// Quem espera a página mais antiga em andamento.
    waiting: Vec<oneshot::Sender<()>>,
    /// Identifica o pedido em andamento, para o prazo dele.
    request: u64,
    /// O último pedido falhou: só tenta de novo quando a pessoa pedir.
    failed: bool,
}

impl Store {
    pub fn replace(&mut self, messages: Vec<ChatMessage>, has_more: bool, next: Option<i64>) {
        self.messages = messages.into_iter().map(Rc::new).collect();
        self.messages.sort_by_key(|m| m.seq);
        self.has_more = has_more;
        self.next_before_seq = next;
        self.finish_older(false);
    }

    /// Junta o snapshot do daemon sem perder o histórico já aberto.
    pub fn merge(
        &mut self,
        messages: Vec<ChatMessage>,
        has_more: bool,
        next: Option<i64>,
    ) -> Vec<(i64, Change)> {
        let contiguous = match (self.last_seq(), messages.first()) {
            (Some(last), Some(first)) => first.seq <= last + 1,
            _ => false,
        };
        if !contiguous {
            let before: Vec<i64> = self.messages.iter().map(|m| m.seq).collect();
            self.replace(messages, has_more, next);
            let same = self.messages.iter().map(|m| m.seq).eq(before);
            return if same {
                Vec::new()
            } else {
                vec![(0, Change::Rebuilt)]
            };
        }
        messages
            .into_iter()
            .map(|message| (message.seq, self.upsert(message)))
            .filter(|(_, change)| *change != Change::None)
            .collect()
    }

    /// Página mais antiga pedida por [`Store::older`].
    pub fn prepend(&mut self, messages: Vec<ChatMessage>, has_more: bool, next: Option<i64>) {
        let known = self.messages.first().map(|m| m.seq);
        self.messages.extend(
            messages
                .into_iter()
                .filter(|m| known.is_none_or(|known| m.seq < known))
                .map(Rc::new),
        );
        self.messages.sort_by_key(|m| m.seq);
        self.has_more = has_more;
        self.next_before_seq = next;
        self.finish_older(false);
    }

    pub fn upsert(&mut self, message: ChatMessage) -> Change {
        match self.messages.binary_search_by_key(&message.seq, |m| m.seq) {
            Ok(index) if *self.messages[index] == message => Change::None,
            Ok(index) => {
                self.messages[index] = Rc::new(message);
                Change::Updated
            }
            Err(index) => {
                let last = index == self.messages.len();
                self.messages.insert(index, Rc::new(message));
                if last {
                    Change::Pushed
                } else {
                    Change::Rebuilt
                }
            }
        }
    }

    /// Devolve o `seq` da mensagem, se for conhecida.
    pub fn delete(&mut self, id: &str, now_ms: i64) -> Option<i64> {
        let message = self.messages.iter_mut().find(|m| m.id == id)?;
        Rc::make_mut(message).mark_deleted(now_ms);
        Some(message.seq)
    }

    pub fn by_id(&self, id: &str) -> Option<&Msg> {
        self.messages.iter().rev().find(|m| m.id == id)
    }

    pub fn by_seq(&self, seq: i64) -> Option<&Msg> {
        let index = self.messages.binary_search_by_key(&seq, |m| m.seq).ok()?;
        Some(&self.messages[index])
    }

    pub fn iter(&self) -> impl DoubleEndedIterator<Item = &Msg> {
        self.messages.iter()
    }

    pub fn last_seq(&self) -> Option<i64> {
        self.messages.last().map(|m| m.seq)
    }

    pub fn has_more(&self) -> bool {
        self.has_more
    }

    /// Termina o pedido de histórico em andamento. Devolve se havia um.
    pub fn finish_older(&mut self, failed: bool) -> bool {
        self.failed = failed;
        let waiting = std::mem::take(&mut self.waiting);
        let any = !waiting.is_empty();
        for waiter in waiting {
            let _ = waiter.send(());
        }
        any
    }

    fn slice(&self, from: usize, to: usize) -> ChatSlice<Msg> {
        ChatSlice::new(
            self.messages[from..to].to_vec(),
            // Depois de uma falha, a janela para de pedir sozinha.
            from == 0 && (!self.has_more || self.failed),
            to == self.messages.len(),
        )
    }

    fn older(&self, before: i64, limit: usize) -> ChatSlice<Msg> {
        let end = self.messages.partition_point(|m| m.seq < before);
        self.slice(end.saturating_sub(limit), end)
    }

    fn newer(&self, after: i64, limit: usize) -> ChatSlice<Msg> {
        let start = self.messages.partition_point(|m| m.seq <= after);
        self.slice(start, (start + limit).min(self.messages.len()))
    }

    fn around(&self, seq: i64, before: usize, after: usize) -> Option<ChatSlice<Msg>> {
        let at = self.messages.binary_search_by_key(&seq, |m| m.seq).ok()?;
        let to = (at + after + 1).min(self.messages.len());
        Some(self.slice(at.saturating_sub(before), to))
    }

    /// Faltam mensagens para completar a página antes de `before`.
    fn must_fetch(&self, before: i64, limit: usize) -> bool {
        self.has_more && self.messages.partition_point(|m| m.seq < before) < limit
    }
}

/// Fonte do histórico virtual: o [`Store`], completado pelo daemon.
#[derive(Clone)]
pub struct Source {
    pub store: Rc<RefCell<Store>>,
    pub daemon: Daemon,
}

impl Source {
    /// Espera mais uma página do servidor, juntando-se a um pedido em curso.
    pub fn fetch_older(&self, cx: &mut App) -> Task<()> {
        let (done, wait) = oneshot::channel();
        let mut store = self.store.borrow_mut();
        store.waiting.push(done);
        if store.waiting.len() == 1 {
            store.request += 1;
            let before_seq = store
                .next_before_seq
                .or_else(|| store.messages.first().map(|m| m.seq));
            self.daemon.send(IpcCommand::LoadOlderMessages {
                before_seq,
                limit: PAGE,
            });
            let (request, shared) = (store.request, Rc::clone(&self.store));
            cx.spawn(async move |cx| {
                cx.background_executor().timer(OLDER_TIMEOUT).await;
                let mut store = shared.borrow_mut();
                if store.request == request && !store.waiting.is_empty() {
                    store.finish_older(true);
                }
            })
            .detach();
        }
        cx.spawn(async move |_| {
            let _ = wait.await;
        })
    }
}

impl ChatHistorySource for Source {
    type Message = Msg;
    type Key = i64;

    fn key(message: &Msg) -> i64 {
        message.seq
    }

    fn latest(&self, limit: usize, _: &mut App) -> Task<ChatSlice<Msg>> {
        Task::ready(self.store.borrow().older(i64::MAX, limit))
    }

    fn older(&self, before: &i64, limit: usize, cx: &mut App) -> Task<ChatSlice<Msg>> {
        let before = *before;
        if !self.store.borrow().must_fetch(before, limit) {
            return Task::ready(self.store.borrow().older(before, limit));
        }
        let fetched = self.fetch_older(cx);
        let store = Rc::clone(&self.store);
        cx.spawn(async move |_| {
            fetched.await;
            store.borrow().older(before, limit)
        })
    }

    fn newer(&self, after: &i64, limit: usize, _: &mut App) -> Task<ChatSlice<Msg>> {
        Task::ready(self.store.borrow().newer(*after, limit))
    }

    fn around(
        &self,
        target: &i64,
        before: usize,
        after: usize,
        _: &mut App,
    ) -> Task<Option<ChatSlice<Msg>>> {
        Task::ready(self.store.borrow().around(*target, before, after))
    }
}

#[cfg(test)]
pub mod tests {
    use super::*;

    pub fn message(seq: i64) -> ChatMessage {
        ChatMessage {
            id: format!("m{seq}"),
            seq,
            user_id: "ana".into(),
            display_name: "Ana".into(),
            body: format!("mensagem {seq}"),
            reply_to: None,
            media_id: None,
            media_width: None,
            media_height: None,
            media_mime: None,
            created_at: seq * 1000,
            deleted_at: None,
        }
    }

    fn store(range: std::ops::Range<i64>, has_more: bool) -> Store {
        let mut store = Store::default();
        store.replace(range.map(message).collect(), has_more, None);
        store
    }

    fn seqs(slice: &ChatSlice<Msg>) -> Vec<i64> {
        slice.messages.iter().map(|m| m.seq).collect()
    }

    #[test]
    fn pages_follow_the_order_and_mark_the_edges() {
        let store = store(10..20, false);
        let page = store.older(i64::MAX, 3);
        assert_eq!(seqs(&page), [17, 18, 19]);
        assert!(page.at_end && !page.at_start);
        let page = store.older(12, 5);
        assert_eq!(seqs(&page), [10, 11]);
        assert!(page.at_start && !page.at_end);
        assert_eq!(seqs(&store.newer(17, 5)), [18, 19]);
        assert_eq!(seqs(&store.around(15, 1, 2).unwrap()), [14, 15, 16, 17]);
        assert!(store.around(99, 1, 1).is_none());
    }

    #[test]
    fn older_history_is_fetched_only_when_missing() {
        let mut store = store(10..20, true);
        assert!(store.must_fetch(15, 6));
        assert!(!store.must_fetch(15, 5));
        assert!(!store.older(15, 50).at_start, "ainda há mais no servidor");

        store.prepend((5..12).map(message).collect(), false, None);
        assert_eq!(store.iter().map(|m| m.seq).collect::<Vec<_>>(), {
            (5..20).collect::<Vec<_>>()
        });
        assert!(!store.must_fetch(15, 50));
        assert!(store.older(15, 50).at_start);
    }

    #[test]
    fn a_failed_fetch_stops_automatic_retries() {
        let mut store = store(10..12, true);
        let (done, mut wait) = oneshot::channel();
        store.waiting.push(done);
        assert!(store.finish_older(true));
        assert!(wait.try_recv().is_ok());
        assert!(store.older(10, 50).at_start);
        assert!(!store.finish_older(false), "nada mais esperando");
    }

    #[test]
    fn changes_say_how_the_screen_must_follow() {
        let mut store = store(1..4, false);
        assert_eq!(store.upsert(message(3)), Change::None);
        assert_eq!(store.upsert(message(5)), Change::Pushed);
        assert_eq!(store.upsert(message(4)), Change::Rebuilt);
        let mut edited = message(5);
        edited.body = "outra".into();
        assert_eq!(store.upsert(edited), Change::Updated);

        assert_eq!(store.delete("m2", 9), Some(2));
        let deleted = store.by_seq(2).unwrap();
        assert!(deleted.body.is_empty() && deleted.deleted_at == Some(9));
        assert_eq!(store.delete("desconhecida", 9), None);
    }

    #[test]
    fn snapshots_keep_open_history_unless_there_is_a_gap() {
        let mut store = store(1..10, false);
        let changes = store.merge((8..12).map(message).collect(), true, None);
        assert_eq!(changes, [(10, Change::Pushed), (11, Change::Pushed)]);
        assert!(!store.has_more(), "o começo já estava aberto");

        let changes = store.merge((50..52).map(message).collect(), true, None);
        assert_eq!(changes, [(0, Change::Rebuilt)]);
        assert_eq!(store.iter().count(), 2);
        assert!(store.has_more());
        assert_eq!(store.merge(Vec::new(), false, None), [(0, Change::Rebuilt)]);
        assert!(store.merge(Vec::new(), false, None).is_empty());
    }
}
