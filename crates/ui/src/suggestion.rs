//! As frases que o campo de mensagem sugere enquanto está vazio.

use std::hash::{BuildHasher as _, RandomState};

use coss_gpui::ComposerState;
use coss_gpui::kit::base::input::IndentInline;
use coss_gpui::kit::{Entity, InteractiveElement};

const PHRASES: [&str; 8] = [
    "E o pubg?",
    "E o terraria?",
    "Bora",
    "E o lol?",
    "E o minecraft?",
    "E o xadrez?",
    "Cadê vocês?",
    "Só mais uma",
];

/// A frase à vista. Outra é sorteada sempre que o campo volta a ficar vazio.
pub struct Suggestion {
    index: usize,
    draft_empty: bool,
}

impl Suggestion {
    pub fn new() -> Self {
        Self {
            index: random() % PHRASES.len(),
            draft_empty: true,
        }
    }

    pub fn phrase(&self) -> &'static str {
        PHRASES[self.index]
    }

    /// Acompanha o rascunho. Diz se ele passou a ter texto ou deixou de ter.
    pub fn draft_changed(&mut self, empty: bool) -> bool {
        let changed = self.draft_empty != empty;
        self.draft_empty = empty;
        if changed && empty {
            self.index = another(self.index, random());
        }
        changed
    }
}

/// Um índice diferente de `current`, com a mesma chance para todos os outros.
fn another(current: usize, random: usize) -> usize {
    (current + 1 + random % (PHRASES.len() - 1)) % PHRASES.len()
}

/// As chaves do `RandomState` mudam a cada chamada: basta para um sorteio.
fn random() -> usize {
    RandomState::new().hash_one(()) as usize
}

/// Com o campo vazio, o Tab escreve `phrase` nele. Com texto, segue mudando o
/// foco, como o Shift+Tab (que é outra ação) sempre faz.
pub fn fill_on_tab<E: InteractiveElement>(
    element: E,
    composer: &Entity<ComposerState>,
    phrase: &'static str,
) -> E {
    let composer = composer.clone();
    element.capture_action(move |_: &IndentInline, window, cx| {
        if !composer.read(cx).is_empty() {
            return cx.propagate();
        }
        cx.stop_propagation();
        // `insert` deixa o cursor no fim; `set_value` o levaria ao começo.
        let input = composer.read(cx).input().clone();
        input.update(cx, |input, cx| input.insert(phrase, window, cx));
    })
}

#[cfg(test)]
mod tests {
    use coss_gpui::kit::base::Root;
    use coss_gpui::kit::{
        AppContext as _, Context, IntoElement, ParentElement as _, Render, Styled as _, Window, div,
    };
    use coss_gpui::{Button, Composer, ComposerInput};
    use gpui::{TestAppContext, VisualTestContext};

    use super::*;

    #[test]
    fn another_phrase_is_never_the_same() {
        for current in 0..PHRASES.len() {
            let drawn: std::collections::HashSet<_> = (0..PHRASES.len() - 1)
                .map(|r| another(current, r))
                .collect();
            // Todas as outras sete, e só elas.
            assert_eq!(drawn.len(), PHRASES.len() - 1);
            assert!(!drawn.contains(&current));
            assert!(another(current, usize::MAX) < PHRASES.len());
        }
    }

    #[test]
    fn a_new_phrase_comes_only_when_the_draft_empties() {
        let mut suggestion = Suggestion::new();
        for _ in 0..200 {
            let before = suggestion.phrase();
            assert!(!suggestion.draft_changed(true));
            assert!(suggestion.draft_changed(false));
            assert!(!suggestion.draft_changed(false));
            assert_eq!(suggestion.phrase(), before);
            assert!(suggestion.draft_changed(true));
            assert_ne!(suggestion.phrase(), before);
        }
    }

    struct View(Entity<ComposerState>);

    impl Render for View {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            fill_on_tab(div(), &self.0, "Cadê vocês?")
                .size_full()
                .child(Button::new("before").label("Antes"))
                .child(Composer::new(&self.0).input(ComposerInput::new()))
                .child(Button::new("after").label("Depois"))
        }
    }

    /// O campo, já com o foco, em uma janela com a mesma raiz do aplicativo:
    /// é dela o Tab que muda o foco.
    fn open(cx: &mut TestAppContext) -> (Entity<ComposerState>, &mut VisualTestContext) {
        cx.update(coss_gpui::init);
        let mut composer = None;
        let (_, cx) = cx.add_window_view(|window, cx| {
            let state = cx.new(|cx| ComposerState::new(window, cx));
            composer = Some(state.clone());
            let view = cx.new(|_| View(state));
            Root::new(view, window, cx)
        });
        let composer = composer.expect("a janela criou o campo");
        composer.update_in(cx, |composer, window, cx| composer.focus(window, cx));
        cx.run_until_parked();
        (composer, cx)
    }

    fn state(composer: &Entity<ComposerState>, cx: &mut VisualTestContext) -> (String, bool) {
        cx.run_until_parked();
        composer.update_in(cx, |composer, window, cx| {
            let focused = composer.focus_handle(cx).is_focused(window);
            (composer.text(), focused)
        })
    }

    #[gpui::test]
    fn tab_fills_an_empty_draft_and_then_moves_on(cx: &mut TestAppContext) {
        let (composer, cx) = open(cx);
        cx.simulate_keystrokes("tab");
        assert_eq!(state(&composer, cx), ("Cadê vocês?".to_owned(), true));
        let (cursor, end) = composer.read_with(cx, |composer, cx| {
            (composer.input().read(cx).cursor(), composer.text().len())
        });
        assert_eq!(cursor, end);
        cx.simulate_keystrokes("tab");
        assert_eq!(state(&composer, cx), ("Cadê vocês?".to_owned(), false));
    }

    #[gpui::test]
    fn tab_keeps_a_written_draft(cx: &mut TestAppContext) {
        let (composer, cx) = open(cx);
        cx.simulate_input("oi");
        cx.simulate_keystrokes("tab");
        assert_eq!(state(&composer, cx), ("oi".to_owned(), false));
    }

    #[gpui::test]
    fn shift_tab_never_fills(cx: &mut TestAppContext) {
        let (composer, cx) = open(cx);
        cx.simulate_keystrokes("shift-tab");
        assert_eq!(state(&composer, cx), (String::new(), false));
    }
}
