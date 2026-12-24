//! The first screen: the address of a gateway, then its sign-in.

use crate::{
    dialogs::main_button,
    i18n::{t, ta},
    prefs::Env,
    server::explain,
    theme::Tokens,
    ui::{self, icon, quiet_button},
};
use gpui_kit::assets::IconName;
use gpui_kit::component::input::{Input, InputEvent, InputState, Textarea, TextareaState};
use gpui_kit::component::switch::Switch;
use gpui_kit::component::{Disableable as _, Sizable as _, TitleBar, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use hermes_client::auth::{self, Credential, Probe, Provider};
use hermes_client::endpoint::Endpoint;
use hermes_client::error::Error;
use hermes_client::store::{self, Connection, Store};
use std::net::{IpAddr, Ipv6Addr};
use std::sync::Arc;

pub enum ConnectEvent {
    Done(Connection),
}

enum Step {
    Address,
    SignIn { endpoint: Endpoint, probe: Probe },
}

pub struct Connect {
    store: Arc<Store>,
    step: Step,
    saved: Vec<Connection>,
    found: Vec<Connection>,
    /// The saved connection that needs a new sign-in. It keeps its id and name.
    again: Option<Connection>,
    address: Entity<InputState>,
    label: Entity<InputState>,
    headers: Entity<TextareaState>,
    user: Entity<InputState>,
    password: Entity<InputState>,
    token: Entity<InputState>,
    insecure: bool,
    /// The headers and the certificate choice came from a saved connection and are for its server only.
    borrowed: bool,
    /// The server that got the headers and the certificate choice. They stay with it.
    bound: Option<String>,
    advanced: bool,
    use_token: bool,
    busy: Option<&'static str>,
    error: Option<String>,
    /// Dropping it cancels the running step.
    work: Option<Task<()>>,
    _subscriptions: Vec<Subscription>,
}

impl EventEmitter<ConnectEvent> for Connect {}

impl Connect {
    pub fn new(store: Arc<Store>, again: Option<Connection>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let mut field = |hint: &'static str, masked: bool| {
            cx.new(|cx| InputState::new(window, cx).placeholder(hint).masked(masked))
        };
        let address = field("https://hermes.example.com", false);
        let label = field(t("connect.label"), false);
        let user = field(t("connect.username"), false);
        let password = field(t("connect.password"), true);
        let token = field(t("connect.token_paste"), true);
        let headers =
            cx.new(|cx| TextareaState::new(window, cx).auto_grow(2, 5).placeholder(t("connect.headers_help")));
        let subscriptions = [&address, &label, &user, &password, &token]
            .into_iter()
            .map(|field| {
                cx.subscribe_in(field, window, |this, field, event, window, cx| match event {
                    InputEvent::PressEnter { .. } if *field == this.user => {
                        this.password.update(cx, |password, cx| password.focus(window, cx));
                    }
                    InputEvent::PressEnter { .. } => this.next(window, cx),
                    InputEvent::Change => {
                        if *field == this.address {
                            this.address_changed(window, cx);
                        }
                        this.error = None;
                        cx.notify();
                    }
                    _ => {}
                })
            })
            .collect();
        let saved = store.list();
        let mut this = Self {
            store,
            step: Step::Address,
            saved,
            found: Vec::new(),
            again: None,
            address,
            label,
            headers,
            user,
            password,
            token,
            insecure: false,
            borrowed: false,
            bound: None,
            advanced: false,
            use_token: false,
            busy: None,
            error: None,
            work: None,
            _subscriptions: subscriptions,
        };
        match again {
            Some(connection) => this.sign_in_again(connection, window, cx),
            None => {
                this.look_for_other_apps(cx);
                this.address.update(cx, |address, cx| address.focus(window, cx));
            }
        }
        this
    }

    /// Servers saved by the Electron apps on this PC.
    fn look_for_other_apps(&mut self, cx: &mut Context<Self>) {
        let Some(appdata) = std::env::var_os("APPDATA").map(std::path::PathBuf::from) else { return };
        cx.spawn(async move |this, cx| {
            let found = cx.background_spawn(async move { store::importable(&appdata) }).await;
            let _ = this.update(cx, |this, cx| {
                let known = |c: &Connection| this.saved.iter().any(|s| s.endpoint.base == c.endpoint.base);
                this.found = found.into_iter().filter(|c| !known(c)).collect();
                cx.notify();
            });
        })
        .detach();
    }

    fn sign_in_again(&mut self, connection: Connection, window: &mut Window, cx: &mut Context<Self>) {
        self.fill(&connection, window, cx);
        self.again = Some(connection);
        self.next(window, cx);
    }

    fn fill(&mut self, connection: &Connection, window: &mut Window, cx: &mut Context<Self>) {
        let lines: Vec<_> =
            connection.endpoint.headers.iter().map(|(name, value)| format!("{name}: {value}")).collect();
        self.advanced = !lines.is_empty();
        self.insecure = connection.endpoint.accept_invalid_certs;
        self.borrowed = true;
        self.address.update(cx, |field, cx| field.set_value(connection.endpoint.base.clone(), window, cx));
        self.label.update(cx, |field, cx| field.set_value(connection.label.clone(), window, cx));
        self.headers.update(cx, |field, cx| field.set_value(lines.join("\n"), window, cx));
        if let Credential::Bearer { user, .. } = &connection.credential {
            self.user.update(cx, |field, cx| field.set_value(user.clone(), window, cx));
        }
    }

    fn address_changed(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.give_back(window, cx);
        let host = self.endpoint(cx).ok().map(|endpoint| endpoint.host().to_owned());
        if self.bound.is_some() && self.bound != host {
            self.bound = None;
            self.insecure = false;
            self.headers.update(cx, |field, cx| field.set_value("", window, cx));
        }
    }

    /// Forgets what `fill` brought along, before it can reach another server.
    fn give_back(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if std::mem::take(&mut self.borrowed) {
            self.again = None;
            self.insecure = false;
            self.headers.update(cx, |field, cx| field.set_value("", window, cx));
            self.label.update(cx, |field, cx| field.set_value("", window, cx));
        }
    }

    /// Runs one step. A failure stays in the card and the typed text is kept.
    fn run<T: 'static>(
        &mut self,
        label: &'static str,
        work: impl Future<Output = Result<T, Error>> + 'static,
        window: &mut Window,
        cx: &mut Context<Self>,
        then: impl FnOnce(&mut Self, T, &mut Window, &mut Context<Self>) + 'static,
    ) {
        self.busy = Some(label);
        self.error = None;
        self.work = Some(cx.spawn_in(window, async move |this, cx| {
            let result = work.await;
            let _ = this.update_in(cx, |this, window, cx| {
                this.busy = None;
                match result {
                    Ok(value) => then(this, value, window, cx),
                    Err(error) => this.error = Some(this.words(&error)),
                }
                cx.notify();
            });
        }));
        cx.notify();
    }

    fn words(&self, error: &Error) -> String {
        match error {
            Error::BadCredentials
                if self.use_token || !matches!(&self.step, Step::SignIn { probe, .. } if has_password(probe)) =>
            {
                t("connect.bad_token").into()
            }
            Error::BadCredentials => t("connect.bad_login").into(),
            Error::Incompatible(_) => t("connect.too_old").into(),
            Error::Network(_) | Error::Offline => t("connect.probe_error").into(),
            other => explain(other),
        }
    }

    fn endpoint(&self, cx: &App) -> Result<Endpoint, Error> {
        let mut typed = self.address.read(cx).value().trim().to_owned();
        let headers = self.headers.read(cx).value().to_string();
        let headers: Vec<_> = headers
            .lines()
            .filter_map(|line| line.split_once(':'))
            .map(|(name, value)| (name.trim().to_owned(), value.trim().to_owned()))
            .collect();
        // Plain HTTP on the internet only when it was typed out: the sign-in would travel in the open.
        if !typed.contains("://") && is_public(&typed) {
            typed = format!("https://{typed}");
        }
        let mut endpoint = Endpoint::parse(&typed)?.with_headers(headers)?;
        endpoint.accept_invalid_certs = self.insecure;
        Ok(endpoint)
    }

    /// Continue, or sign in, depending on the step.
    fn next(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.busy.is_some() {
            return;
        }
        let rt = Env::get(cx).rt.clone();
        let (endpoint, probe) = match &self.step {
            Step::Address => {
                let endpoint = match self.endpoint(cx) {
                    Ok(endpoint) => endpoint,
                    Err(error) => {
                        self.error = Some(error.to_string());
                        cx.notify();
                        return;
                    }
                };
                let work = async move { auth::probe(&rt, &endpoint).await.map(|probe| (endpoint, probe)) };
                self.run(t("connect.probing"), work, window, cx, |this, (endpoint, probe), window, cx| {
                    let field = if has_password(&probe) { this.user.clone() } else { this.token.clone() };
                    let field = if field.read(cx).value().is_empty() { field } else { this.password.clone() };
                    this.use_token = false;
                    this.bound = Some(endpoint.host().to_owned());
                    this.step = Step::SignIn { endpoint, probe };
                    field.update(cx, |field, cx| field.focus(window, cx));
                });
                return;
            }
            Step::SignIn { endpoint, probe } => (endpoint.clone(), probe.clone()),
        };
        let target = endpoint.clone();
        match probe.providers.iter().find(|p| p.supports_password).filter(|_| !self.use_token) {
            Some(provider) => {
                let user = self.user.read(cx).value().trim().to_owned();
                let password = self.password.read(cx).value().to_string();
                if user.is_empty() || password.is_empty() {
                    return;
                }
                let provider = provider.name.clone();
                let work = async move {
                    let credential = auth::sign_in_password(&rt, &endpoint, &provider, &user, &password).await?;
                    auth::test_connection(&rt, &endpoint, &credential).await
                };
                self.run(t("connect.signing_in"), work, window, cx, move |this, (_, credential), _, cx| {
                    this.finish(target, credential, cx);
                });
            }
            None => {
                let token = self.token.read(cx).value().trim().to_owned();
                if token.is_empty() {
                    return;
                }
                let work = async move {
                    let credential = auth::sign_in_token(&rt, &endpoint, &token).await?;
                    auth::test_connection(&rt, &endpoint, &credential).await
                };
                self.run(t("connect.signing_in"), work, window, cx, move |this, (_, credential), _, cx| {
                    this.finish(target, credential, cx);
                });
            }
        }
    }

    fn browser(&mut self, provider: String, window: &mut Window, cx: &mut Context<Self>) {
        let Step::SignIn { endpoint, .. } = &self.step else { return };
        let (rt, endpoint, target) = (Env::get(cx).rt.clone(), endpoint.clone(), endpoint.clone());
        let (send, receive) = futures::channel::oneshot::channel::<String>();
        cx.spawn(async move |_, cx| {
            if let Ok(url) = receive.await {
                cx.update(|cx| cx.open_url(&url));
            }
        })
        .detach();
        let work = async move {
            let open = move |url: &str| {
                let _ = send.send(url.to_owned());
            };
            let credential = auth::sign_in_browser(&rt, &endpoint, &provider, open).await?;
            auth::test_connection(&rt, &endpoint, &credential).await
        };
        self.run(t("connect.browser_wait"), work, window, cx, move |this, (_, credential), window, cx| {
            window.activate_window();
            this.finish(target, credential, cx);
        });
    }

    fn finish(&mut self, endpoint: Endpoint, credential: Credential, cx: &mut Context<Self>) {
        let typed = self.label.read(cx).value().trim().to_owned();
        let label = if typed.is_empty() { endpoint.host().to_owned() } else { typed };
        let connection = match self.again.take() {
            Some(old) => Connection { label, endpoint, credential, ..old },
            None => match self.saved.iter().find(|c| c.endpoint.base == endpoint.base) {
                Some(old) => Connection { label, endpoint, credential, ..old.clone() },
                None => Connection::new(label, endpoint, credential),
            },
        };
        self.done(connection, cx);
    }

    fn done(&mut self, connection: Connection, cx: &mut Context<Self>) {
        let saved = self.store.save(&connection).and_then(|()| self.store.set_last_used(&connection.id));
        match saved {
            Ok(()) => cx.emit(ConnectEvent::Done(connection)),
            Err(error) => self.error = Some(error.to_string()),
        }
        cx.notify();
    }

    /// A server from the lists. With a working sign-in it opens at once.
    fn choose(&mut self, connection: Connection, saved: bool, window: &mut Window, cx: &mut Context<Self>) {
        if self.busy.is_some() {
            return;
        }
        if saved && connection.credential != Credential::None {
            self.done(connection, cx);
            return;
        }
        self.fill(&connection, window, cx);
        if connection.credential == Credential::None {
            self.again = saved.then_some(connection);
            self.next(window, cx);
            return;
        }
        // Found in another app: use its sign-in if the server still takes it.
        let rt = Env::get(cx).rt.clone();
        let (endpoint, credential) = (connection.endpoint.clone(), connection.credential.clone());
        self.busy = Some(t("connect.signing_in"));
        self.work = Some(cx.spawn_in(window, async move |this, cx| {
            let result = auth::test_connection(&rt, &endpoint, &credential).await;
            let _ = this.update_in(cx, |this, window, cx| {
                this.busy = None;
                match result {
                    Ok((_, credential)) => {
                        this.done(Connection { credential, ..connection }, cx);
                    }
                    Err(error) if error.is_transient() => this.error = Some(this.words(&error)),
                    Err(_) => this.next(window, cx),
                }
                cx.notify();
            });
        }));
        cx.notify();
    }

    fn back(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.work = None;
        self.busy = None;
        self.error = None;
        self.again = None;
        self.give_back(window, cx);
        self.step = Step::Address;
        self.password.update(cx, |field, cx| field.set_value("", window, cx));
        self.token.update(cx, |field, cx| field.set_value("", window, cx));
        cx.notify();
    }

    // ---- drawing ----

    fn field(&self, label: &'static str, input: impl IntoElement, tk: &Tokens) -> Div {
        v_flex().gap_1p5().child(div().text_size(rems(0.78)).text_color(tk.text_soft).child(label)).child(input)
    }

    fn render_list(
        &self,
        title: &'static str,
        list: &[Connection],
        saved: bool,
        tk: &Tokens,
        cx: &mut Context<Self>,
    ) -> Option<Div> {
        if list.is_empty() {
            return None;
        }
        Some(v_flex().gap_1().child(div().text_size(rems(0.75)).text_color(tk.text_faint).child(title)).children(
            list.iter().cloned().enumerate().map(|(ix, connection)| {
                let (label, host) = (connection.label.clone(), connection.endpoint.host().to_owned());
                h_flex()
                    .id((if saved { "saved" } else { "found" }, ix))
                    .h(px(44.))
                    .px_3()
                    .gap_3()
                    .rounded(px(7.))
                    .bg(tk.fill)
                    .hover(|d| d.bg(tk.fill_strong))
                    .cursor_pointer()
                    .child(icon(IconName::Server, 16.).text_color(tk.text_soft2))
                    .child(
                        v_flex()
                            .flex_1()
                            .min_w_0()
                            .child(div().truncate().text_size(rems(0.8438)).child(label))
                            .child(div().truncate().text_size(rems(0.7)).text_color(tk.text_faint).child(host)),
                    )
                    .child(icon(IconName::ChevronRight, 14.).text_color(tk.text_faint))
                    .on_click(
                        cx.listener(move |this, _, window, cx| this.choose(connection.clone(), saved, window, cx)),
                    )
            }),
        ))
    }

    fn render_address(&self, tk: &Tokens, cx: &mut Context<Self>) -> Div {
        let busy = self.busy.is_some();
        v_flex()
            .gap_4()
            .child(self.field(t("connect.url"), Input::new(&self.address).disabled(busy), tk))
            .child(Input::new(&self.label).disabled(busy))
            .child(
                h_flex()
                    .id("advanced")
                    .gap_1()
                    .cursor_pointer()
                    .text_size(rems(0.78))
                    .text_color(tk.text_soft2)
                    .child(icon(if self.advanced { IconName::ChevronDown } else { IconName::ChevronRight }, 13.))
                    .child(t("connect.advanced"))
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.advanced = !this.advanced;
                        cx.notify();
                    })),
            )
            .when(self.advanced, |d| {
                d.child(Textarea::new(&self.headers).disabled(busy)).child(
                    Switch::new("insecure").small().checked(self.insecure).label(t("connect.insecure")).on_change(
                        cx.listener(|this, on: &bool, _, cx| {
                            this.insecure = *on;
                            cx.notify();
                        }),
                    ),
                )
            })
            .child(
                h_flex().justify_end().child(
                    main_button("continue", t("connect.next"), false)
                        .disabled(busy || self.address.read(cx).value().trim().is_empty())
                        .on_click(cx.listener(|this, _, window, cx| this.next(window, cx))),
                ),
            )
    }

    fn render_sign_in(&self, endpoint: &Endpoint, probe: &Probe, tk: &Tokens, cx: &mut Context<Self>) -> Div {
        let busy = self.busy.is_some();
        let password = has_password(probe) && !self.use_token;
        let others: Vec<&Provider> =
            probe.providers.iter().filter(|p| !p.supports_password && probe.native_pkce).collect();
        let token = !password && (others.is_empty() || self.use_token);
        v_flex()
            .gap_4()
            .child(
                h_flex()
                    .gap_2()
                    .text_size(rems(0.8438))
                    .child(icon(IconName::Server, 16.).text_color(tk.accent_text))
                    .child(div().min_w_0().truncate().child(shown(endpoint)))
                    .child(div().flex_none().text_color(tk.text_faint).child(format!("v{}", probe.version))),
            )
            .when(password, |d| {
                d.child(div().text_size(rems(0.8)).text_color(tk.text_soft2).child(t("connect.needs_password")))
                    .child(self.field(t("connect.username"), Input::new(&self.user).disabled(busy), tk))
                    .child(self.field(
                        t("connect.password"),
                        Input::new(&self.password).mask_toggle().disabled(busy),
                        tk,
                    ))
            })
            .when(token, |d| {
                d.child(self.field(t("connect.token"), Input::new(&self.token).mask_toggle().disabled(busy), tk))
            })
            .when(!self.use_token, |d| {
                d.children(others.into_iter().enumerate().map(|(ix, provider)| {
                    let name = provider.name.clone();
                    let label = if provider.display_name.is_empty() { &provider.name } else { &provider.display_name };
                    quiet_button(("browser", ix), cx)
                        .outline()
                        .label(ta("connect.sign_in_with", label))
                        .disabled(busy)
                        .on_click(cx.listener(move |this, _, window, cx| this.browser(name.clone(), window, cx)))
                }))
            })
            .child(
                h_flex()
                    .justify_between()
                    .child(
                        h_flex()
                            .gap_1()
                            .child(
                                quiet_button("back", cx)
                                    .label(t("connect.back"))
                                    .on_click(cx.listener(|this, _, window, cx| this.back(window, cx))),
                            )
                            .when(!probe.providers.is_empty(), |d| {
                                let label =
                                    if self.use_token { t("connect.use_password") } else { t("connect.use_token") };
                                d.child(quiet_button("use-token", cx).label(label).disabled(busy).on_click(
                                    cx.listener(|this, _, _, cx| {
                                        this.use_token = !this.use_token;
                                        this.error = None;
                                        cx.notify();
                                    }),
                                ))
                            }),
                    )
                    .when(password || token, |d| {
                        let field = if password { &self.password } else { &self.token };
                        d.child(
                            main_button("sign-in", t("connect.sign_in"), false)
                                .disabled(busy || field.read(cx).value().is_empty())
                                .on_click(cx.listener(|this, _, window, cx| this.next(window, cx))),
                        )
                    }),
            )
    }
}

impl Render for Connect {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let tk = Tokens::get(cx);
        let address = matches!(self.step, Step::Address);
        let body = match &self.step {
            Step::Address => self.render_address(&tk, cx),
            Step::SignIn { endpoint, probe } => self.render_sign_in(endpoint, probe, &tk, cx),
        };
        v_flex()
            .size_full()
            .bg(tk.canvas)
            .text_color(tk.text)
            .child(
                TitleBar::new()
                    .h(px(44.))
                    .bg(tk.canvas)
                    .border_b_0()
                    .child(div().text_size(rems(0.8438)).font_weight(FontWeight::SEMIBOLD).child("Hermes Light")),
            )
            .child(
                div().id("connect").flex_1().min_h_0().overflow_y_scroll().child(
                    v_flex().min_h_full().items_center().justify_center().py_8().px_4().child(
                        v_flex()
                            .w_full()
                            .max_w(px(460.))
                            .gap_6()
                            .child(
                                v_flex()
                                    .gap_2()
                                    .child(ui::title(
                                        if self.again.is_some() { t("conn.signin_title") } else { t("connect.title") },
                                        32.,
                                    ))
                                    .child(div().text_size(rems(0.875)).text_color(tk.text_soft2).child(
                                        match (&self.again, &self.step) {
                                            (Some(_), _) => t("conn.signed_out_body"),
                                            (None, Step::Address) => t("connect.help"),
                                            (None, Step::SignIn { .. }) => t("connect.sign_in_help"),
                                        },
                                    )),
                            )
                            .child(
                                v_flex()
                                    .p_5()
                                    .gap_4()
                                    .rounded(px(12.))
                                    .border_1()
                                    .border_color(tk.line)
                                    .bg(tk.panel)
                                    .child(body)
                                    .when_some(self.busy, |d, busy| {
                                        d.child(
                                            h_flex()
                                                .gap_2()
                                                .text_size(rems(0.8))
                                                .text_color(tk.text_soft2)
                                                .child(ui::Spinner::new(14.))
                                                .child(busy),
                                        )
                                    })
                                    .when_some(self.error.clone(), |d, error| {
                                        d.child(
                                            h_flex()
                                                .items_start()
                                                .gap_2()
                                                .text_size(rems(0.8))
                                                .text_color(tk.bad)
                                                .child(icon(IconName::CircleAlert, 15.).mt(px(2.)).flex_none())
                                                .child(div().min_w_0().child(error)),
                                        )
                                    }),
                            )
                            .when(address, |d| {
                                d.children(self.render_list(t("connect.saved"), &self.saved, true, &tk, cx))
                                    .children(self.render_list(t("connect.import"), &self.found, false, &tk, cx))
                            }),
                    ),
                ),
            )
    }
}

/// The address without `https://`. Plain HTTP stays visible.
fn shown(endpoint: &Endpoint) -> String {
    if endpoint.base.starts_with("http://") { endpoint.base.clone() } else { endpoint.host().to_owned() }
}

fn has_password(probe: &Probe) -> bool {
    probe.providers.iter().any(|p| p.supports_password)
}

/// `hermes.example.com` and `8.8.8.8`, but not `localhost`, `192.168.0.4` or `mypc.local`.
fn is_public(typed: &str) -> bool {
    let place = typed.split('/').next().unwrap_or_default();
    let host = match place.strip_prefix('[') {
        Some(rest) => rest.split(']').next(),
        None if place.parse::<Ipv6Addr>().is_ok() => Some(place),
        None => place.split(':').next(),
    };
    let host = host.unwrap_or_default();
    match host.parse::<IpAddr>() {
        Ok(IpAddr::V4(ip)) => {
            // 100.64.0.0/10 is what Tailscale hands out.
            let shared = ip.octets()[0] == 100 && ip.octets()[1] & 0xc0 == 64;
            !(ip.is_loopback() || ip.is_private() || ip.is_link_local() || ip.is_unspecified() || shared)
        }
        Ok(IpAddr::V6(ip)) => {
            !(ip.is_loopback() || ip.is_unique_local() || ip.is_unicast_link_local() || ip.is_unspecified())
        }
        Err(_) => {
            let local = [".local", ".lan", ".localhost", ".internal", ".home.arpa"];
            host.contains('.') && !local.iter().any(|end| host.ends_with(end))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::prelude::v1::test;

    #[test]
    fn https_for_public_places_only() {
        for public in ["hermes.example.com/x", "8.8.8.8:9119", "[2606:4700::1111]:9119/x", "2606:4700::1111"] {
            assert!(is_public(public), "{public}");
        }
        for local in ["192.168.0.4:9119", "100.101.2.3", "[::1]:9119", "fd12::1", "localhost:9119", "desk.local", "pc"]
        {
            assert!(!is_public(local), "{local}");
        }
    }
}
