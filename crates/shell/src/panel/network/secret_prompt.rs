use std::collections::HashMap;

use corona_components::components::{input::on_enter, modal::Dialog};
use corona_network_manager::{NetworkManagerExt, Secret, SecretKind};
use gpui_kit::{
  AppContext, Context, Entity, IntoElement, ParentElement, Styled, Subscription, Window,
  base::input::InputState,
  component::{Sizable, Theme, input::Input},
  div,
  prelude::FluentBuilder,
};

use crate::panel::network::NetworkPanel;
use rust_i18n::t;
use zbus::zvariant::OwnedObjectPath;

pub struct SecretPrompt {
  /// by key: `identity` and `password`, or a VPN's field keys; masked ones get a mask toggle
  inputs: Vec<(String, bool, Entity<InputState>)>,
  /// the request it was built for, a newer one replacing it gets a fresh prompt
  connection: OwnedObjectPath,
  setting: String,
  _submit: Vec<Subscription>,
}

impl NetworkPanel {
  pub fn sync_secret_prompt(&mut self, window: &mut Window, cx: &mut Context<Self>) {
    let Some(request) = cx.network_manager().secret_request(cx) else {
      self.secret_prompt = None;
      return;
    };
    if self
      .secret_prompt
      .as_ref()
      .is_some_and(|p| p.connection == request.connection && p.setting == request.setting)
    {
      return;
    }
    let (connection, setting) = (request.connection.clone(), request.setting.clone());
    let mut fields: Vec<(String, String, bool, String)> = match request.kind {
      SecretKind::Vpn => request
        .fields
        .iter()
        .map(|f| (f.key.clone(), f.label.clone(), f.secret, f.value.clone()))
        .collect(),
      _ => vec![(
        "password".into(),
        t!("app.network.password").into(),
        true,
        String::new(),
      )],
    };
    if request.kind == SecretKind::Enterprise && request.identity.is_none() {
      let label = t!("app.network.username").into();
      fields.insert(0, ("identity".into(), label, false, String::new()));
    }
    let inputs: Vec<_> = fields
      .into_iter()
      .map(|(key, label, masked, value)| {
        let input = cx.new(|cx| {
          InputState::new(window, cx)
            .masked(masked)
            .placeholder(label)
            .default_value(value)
        });
        (key, masked, input)
      })
      .collect();
    // the first empty field, the stored ones are prefilled
    let focus = inputs
      .iter()
      .find(|(_, _, input)| input.read(cx).value().is_empty())
      .or(inputs.first());
    if let Some((_, _, input)) = focus {
      input.update(cx, |input, cx| input.focus(window, cx));
    }
    let submit = inputs
      .iter()
      .map(|(_, _, input)| on_enter(input, window, cx, Self::submit_secret))
      .collect();
    self.secret_prompt = Some(SecretPrompt {
      inputs,
      connection,
      setting,
      _submit: submit,
    });
  }

  fn submit_secret(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
    let Some(prompt) = &self.secret_prompt else {
      return;
    };
    let mut fields: HashMap<String, String> = prompt
      .inputs
      .iter()
      .map(|(key, _, input)| (key.clone(), input.read(cx).value().to_string()))
      .collect();
    let secret = match cx.network_manager().secret_request(cx).map(|r| r.kind) {
      Some(SecretKind::Vpn) => Secret {
        fields,
        ..Default::default()
      },
      _ => Secret {
        password: fields.remove("password").unwrap_or_default(),
        identity: fields.remove("identity"),
        ..Default::default()
      },
    };
    cx.network_manager().clone().answer_secret(cx, Some(secret));
  }

  pub fn secret_prompt(&self, theme: &Theme, cx: &Context<'_, Self>) -> Option<impl IntoElement> {
    let prompt = self.secret_prompt.as_ref()?;
    let request = cx.network_manager().secret_request(cx)?;

    Some(
      Dialog::new(
        "secret",
        t!("app.network.password_for", name = request.name),
        cx.listener(|_, _, _, cx| cx.network_manager().clone().answer_secret(cx, None)),
      )
      .when(request.retry, |d| {
        d.child(
          div()
            .text_xs()
            .text_color(theme.colors.danger)
            .child(t!("app.network.wrong_password")),
        )
      })
      .children(prompt.inputs.iter().map(|(_, masked, input)| {
        Input::new(input)
          .when(*masked, |input| input.mask_toggle())
          .small()
      }))
      .confirm(
        t!("app.common.connect"),
        false,
        false,
        cx.listener(|this, _, window, cx| this.submit_secret(window, cx)),
      ),
    )
  }
}
